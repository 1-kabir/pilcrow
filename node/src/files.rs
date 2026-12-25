//! File explorer backend: path guard, listing, CRUD, text read/save with conflict
//! tokens, chunked upload, range reads and streamed folder zip.
//!
//! Access is exactly the node user's filesystem permissions. Every path is checked
//! by [`guard_path`]: absolute only, no NUL bytes, no `..` components. Recursive
//! delete/copy/zip never follow symlinks; symlinks are handled as links.

use crate::now_ms;
use crate::protocol::{
    encode_file_frame, FileEntry, NodeMessage, PanelMessage,
};
use anyhow::Result;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

/// Default chunk size for chunked upload. Protocol has no hard upload cap.
pub const FILE_CHUNK_SIZE: usize = 8 * 1024 * 1024;
/// Max bytes returned from one range read. Keeps memory bounded on huge files.
pub const MAX_RANGE_CHUNK: u64 = 256 * 1024;
/// Max bytes for editor read/save text. Larger files are rejected with `too_large`.
pub const MAX_TEXT_BYTES: u64 = 2 * 1024 * 1024;
/// Default and max page size for directory listing.
pub const DEFAULT_LIST_LIMIT: u32 = 100;
pub const MAX_LIST_LIMIT: u32 = 1000;
/// Cap on directory scan entries so a huge folder cannot exhaust memory.
pub const MAX_LIST_SCAN: usize = 50_000;
/// Cap on zip entries (classic zip 16-bit count).
pub const MAX_ZIP_ENTRIES: usize = 60_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOpError {
    pub code: String,
    pub path: Option<String>,
    pub message: String,
    pub expected_offset: Option<u64>,
}

impl FileOpError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            path: None,
            message: message.into(),
            expected_offset: None,
        }
    }

    pub fn with_path(mut self, path: &Path) -> Self {
        self.path = Some(path.to_string_lossy().to_string());
        self
    }

    pub fn from_io(path: &Path, err: io::Error) -> Self {
        let code = match err.kind() {
            io::ErrorKind::PermissionDenied => "permission_denied",
            io::ErrorKind::NotFound => "not_found",
            io::ErrorKind::AlreadyExists => "already_exists",
            _ => "io_error",
        };
        let message = match code {
            "permission_denied" => {
                format!("permission denied: {} ({err})", path.display())
            }
            _ => format!("{code}: {} ({err})", path.display()),
        };
        Self {
            code: code.to_string(),
            path: Some(path.to_string_lossy().to_string()),
            message,
            expected_offset: None,
        }
    }

    pub fn path_str(&self) -> String {
        self.path.clone().unwrap_or_default()
    }
}

pub fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().to_string()
}

/// Reject relative paths, NUL bytes and `..` traversal components.
pub fn guard_path(raw: &str) -> Result<PathBuf, FileOpError> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(FileOpError::new(
            "invalid_path",
            format!("invalid path: {raw:?}"),
        ));
    }
    let path = Path::new(raw);
    if !path.is_absolute() {
        return Err(FileOpError::new(
            "invalid_path",
            format!("path must be absolute: {raw}"),
        ));
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir) {
            return Err(FileOpError::new(
                "path_traversal",
                format!("path traversal rejected: {raw}"),
            ));
        }
    }
    Ok(path.to_path_buf())
}

fn mtime_ms(meta: &fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn is_hidden_name(name: &str) -> bool {
    name.starts_with('.') && name != "." && name != ".."
}

fn kind_of(ft: &fs::FileType) -> &'static str {
    if ft.is_symlink() {
        "symlink"
    } else if ft.is_dir() {
        "dir"
    } else if ft.is_file() {
        "file"
    } else {
        "other"
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    hex(&h.finalize())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Hash a file with a streaming 64 KiB buffer (never loads the whole file).
pub fn hash_file(path: &Path) -> Result<String, FileOpError> {
    let mut file = File::open(path).map_err(|e| FileOpError::from_io(path, e))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).map_err(|e| FileOpError::from_io(path, e))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex(&h.finalize()))
}

// ---- operations -----------------------------------------------------------

pub fn list_dir(
    path: &Path,
    offset: u32,
    limit: u32,
    sort: &str,
    order: &str,
    hidden: bool,
    search: Option<&str>,
) -> Result<(Vec<FileEntry>, u64, bool), FileOpError> {
    let meta = fs::metadata(path).map_err(|e| FileOpError::from_io(path, e))?;
    if !meta.is_dir() {
        return Err(FileOpError::new(
            "not_directory",
            format!("not a directory: {}", path.display()),
        )
        .with_path(path));
    }
    let read = fs::read_dir(path).map_err(|e| FileOpError::from_io(path, e))?;
    let query = search.map(|s| s.to_lowercase()).filter(|s| !s.is_empty());
    let mut entries: Vec<FileEntry> = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;
    for item in read {
        scanned += 1;
        if scanned > MAX_LIST_SCAN {
            truncated = true;
            break;
        }
        let item = item.map_err(|e| FileOpError::from_io(path, e))?;
        let name = item.file_name().to_string_lossy().to_string();
        let hidden_flag = is_hidden_name(&name);
        if hidden_flag && !hidden {
            continue;
        }
        if let Some(q) = &query {
            if !name.to_lowercase().contains(q) {
                continue;
            }
        }
        let entry_path = item.path();
        let meta = match fs::symlink_metadata(&entry_path) {
            Ok(m) => m,
            Err(e) => {
                // A vanished entry should not fail the whole listing.
                if e.kind() == io::ErrorKind::NotFound {
                    continue;
                }
                return Err(FileOpError::from_io(&entry_path, e));
            }
        };
        let ft = meta.file_type();
        entries.push(FileEntry {
            name,
            path: path_to_string(&entry_path),
            size: if ft.is_dir() { 0 } else { meta.len() },
            mtime_ms: mtime_ms(&meta),
            kind: kind_of(&ft).to_string(),
            hidden: hidden_flag,
            is_symlink: ft.is_symlink(),
        });
    }
    // Stable deterministic sort with a name tie-break.
    let key = |e: &FileEntry| -> (String, u64) {
        match sort {
            "size" => (String::new(), e.size),
            "mtime" => (String::new(), e.mtime_ms),
            "type" => (e.kind.clone(), 0),
            _ => (e.name.to_lowercase(), 0),
        }
    };
    entries.sort_by(|a, b| {
        let ka = key(a);
        let kb = key(b);
        let ord = ka
            .cmp(&kb)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.name.cmp(&b.name));
        if order.eq_ignore_ascii_case("desc") {
            ord.reverse()
        } else {
            ord
        }
    });
    let total = entries.len() as u64;
    let offset_usize = offset as usize;
    let limit = if limit == 0 {
        DEFAULT_LIST_LIMIT
    } else {
        limit.min(MAX_LIST_LIMIT)
    } as usize;
    let page: Vec<FileEntry> = entries
        .into_iter()
        .skip(offset_usize)
        .take(limit)
        .collect();
    let has_more = (offset_usize + page.len()) < total as usize;
    Ok((page, total, has_more || truncated))
}

pub fn stat_path(path: &Path) -> Result<(u64, u64, String, bool, bool), FileOpError> {
    let meta = fs::symlink_metadata(path).map_err(|e| FileOpError::from_io(path, e))?;
    let ft = meta.file_type();
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    Ok((
        meta.len(),
        mtime_ms(&meta),
        kind_of(&ft).to_string(),
        is_hidden_name(&name),
        ft.is_symlink(),
    ))
}

pub fn read_text(path: &Path) -> Result<(String, u64, String, u64), FileOpError> {
    let meta = fs::metadata(path).map_err(|e| FileOpError::from_io(path, e))?;
    if meta.is_dir() {
        return Err(
            FileOpError::new("is_directory", format!("is a directory: {}", path.display()))
                .with_path(path),
        );
    }
    if meta.len() > MAX_TEXT_BYTES {
        return Err(FileOpError::new(
            "too_large",
            format!(
                "file is too large to edit ({} bytes, limit {MAX_TEXT_BYTES}): {}",
                meta.len(),
                path.display()
            ),
        )
        .with_path(path));
    }
    let bytes = fs::read(path).map_err(|e| FileOpError::from_io(path, e))?;
    let content = String::from_utf8(bytes).map_err(|_| {
        FileOpError::new("not_text", format!("file is not valid UTF-8 text: {}", path.display()))
            .with_path(path)
    })?;
    let hash = sha256_hex(content.as_bytes());
    Ok((content, mtime_ms(&meta), hash, meta.len() as u64))
}

/// Atomic save: write temp file in same directory, sync, rename over target.
/// Conflicting disk state (`expected_mtime_ms`/`expected_hash` mismatch) is
/// reported as `conflict` unless `force` is true.
pub fn save_text(
    path: &Path,
    content: &str,
    expected_mtime_ms: Option<u64>,
    expected_hash: Option<&str>,
    force: bool,
) -> Result<(u64, String, u64), FileOpError> {
    if content.len() as u64 > MAX_TEXT_BYTES {
        return Err(FileOpError::new(
            "too_large",
            format!(
                "save content is {} bytes, limit {MAX_TEXT_BYTES}: {}",
                content.len(),
                path.display()
            ),
        )
        .with_path(path));
    }
    let existing = match fs::symlink_metadata(path) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(FileOpError::from_io(path, e)),
    };
    if let Some(meta) = &existing {
        if meta.is_dir() {
            return Err(
                FileOpError::new("is_directory", format!("is a directory: {}", path.display()))
                    .with_path(path),
            );
        }
        if !force {
            let cur_mtime = mtime_ms(meta);
            let cur_hash = hash_file(path)?;
            let has_token = expected_mtime_ms.is_some() || expected_hash.is_some();
            if !has_token
                || expected_mtime_ms != Some(cur_mtime)
                || expected_hash != Some(cur_hash.as_str())
            {
                return Err(FileOpError::new(
                    "conflict",
                    format!(
                        "file changed on disk: {} (current mtime_ms={cur_mtime}, hash={cur_hash})",
                        path.display()
                    ),
                )
                .with_path(path));
            }
        }
    } else if !force && (expected_mtime_ms.is_some() || expected_hash.is_some()) {
        return Err(FileOpError::new(
            "conflict",
            format!("file no longer exists on disk: {}", path.display()),
        )
        .with_path(path));
    }

    let parent = path.parent().ok_or_else(|| {
        FileOpError::new("invalid_path", format!("path has no parent: {}", path.display()))
            .with_path(path)
    })?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "file".to_string());
    let temp_path = parent.join(format!(
        ".{file_name}.pilcrow-save-{}-{}.tmp",
        std::process::id(),
        now_ms()
    ));
    let write_result = (|| -> Result<(), FileOpError> {
        let mut temp = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
            .map_err(|e| FileOpError::from_io(&temp_path, e))?;
        temp.write_all(content.as_bytes())
            .map_err(|e| FileOpError::from_io(&temp_path, e))?;
        temp.sync_all().map_err(|e| FileOpError::from_io(&temp_path, e))?;
        if let Some(meta) = &existing {
            let _ = fs::set_permissions(&temp_path, meta.permissions());
        }
        drop(temp);
        fs::rename(&temp_path, path).map_err(|e| FileOpError::from_io(path, e))?;
        Ok(())
    })();
    if let Err(err) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(err);
    }
    let meta = fs::metadata(path).map_err(|e| FileOpError::from_io(path, e))?;
    let hash = sha256_hex(content.as_bytes());
    Ok((mtime_ms(&meta), hash, content.len() as u64))
}

pub fn create_entry(path: &Path, kind: &str) -> Result<(), FileOpError> {
    match kind {
        "folder" | "dir" => fs::create_dir(path)
            .map_err(|e| FileOpError::from_io(path, e)),
        "file" => OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map(|_| ())
            .map_err(|e| FileOpError::from_io(path, e)),
        other => Err(FileOpError::new(
            "invalid_request",
            format!("unknown create kind {other:?} (expected file or folder)"),
        )),
    }
}

pub fn rename_entry(path: &Path, new_name: &str) -> Result<PathBuf, FileOpError> {
    if new_name.is_empty()
        || new_name == "."
        || new_name == ".."
        || new_name.contains('/')
        || new_name.contains('\\')
        || new_name.contains('\0')
    {
        return Err(FileOpError::new(
            "invalid_path",
            format!("invalid new name: {new_name:?}"),
        ));
    }
    let parent = path.parent().ok_or_else(|| {
        FileOpError::new("invalid_path", format!("path has no parent: {}", path.display()))
            .with_path(path)
    })?;
    let dest = parent.join(new_name);
    if fs::symlink_metadata(&dest).is_ok() {
        return Err(FileOpError::new(
            "already_exists",
            format!("destination already exists: {}", dest.display()),
        )
        .with_path(&dest));
    }
    if fs::symlink_metadata(path).is_err() {
        return Err(FileOpError::from_io(
            path,
            io::Error::from(io::ErrorKind::NotFound),
        ));
    }
    fs::rename(path, &dest).map_err(|e| FileOpError::from_io(path, e))?;
    Ok(dest)
}

pub fn move_entry(src: &Path, dest: &Path) -> Result<(), FileOpError> {
    let meta = fs::symlink_metadata(src).map_err(|e| FileOpError::from_io(src, e))?;
    if dest == src || dest.starts_with(src) {
        return Err(FileOpError::new(
            "invalid_destination",
            format!(
                "cannot move {} into itself: {}",
                src.display(),
                dest.display()
            ),
        )
        .with_path(dest));
    }
    let _ = meta;
    if fs::symlink_metadata(dest).is_ok() {
        return Err(FileOpError::new(
            "already_exists",
            format!("destination already exists: {}", dest.display()),
        )
        .with_path(dest));
    }
    if let Some(parent) = dest.parent() {
        let pm = fs::metadata(parent).map_err(|e| FileOpError::from_io(parent, e))?;
        if !pm.is_dir() {
            return Err(
                FileOpError::new("not_directory", format!("not a directory: {}", parent.display()))
                    .with_path(parent),
            );
        }
    }
    fs::rename(src, dest).map_err(|e| FileOpError::from_io(src, e))
}

pub fn copy_entry(src: &Path, dest: &Path, recursive: bool) -> Result<(u64, u64), FileOpError> {
    if dest == src || dest.starts_with(src) {
        return Err(FileOpError::new(
            "invalid_destination",
            format!(
                "cannot copy {} into itself: {}",
                src.display(),
                dest.display()
            ),
        )
        .with_path(dest));
    }
    let meta = fs::symlink_metadata(src).map_err(|e| FileOpError::from_io(src, e))?;
    if fs::symlink_metadata(dest).is_ok() {
        return Err(FileOpError::new(
            "already_exists",
            format!("destination already exists: {}", dest.display()),
        )
        .with_path(dest));
    }
    let mut files = 0u64;
    let mut dirs = 0u64;
    copy_inner(src, dest, &meta, recursive, &mut files, &mut dirs)?;
    Ok((files, dirs))
}

fn copy_inner(
    src: &Path,
    dest: &Path,
    meta: &fs::Metadata,
    recursive: bool,
    files: &mut u64,
    dirs: &mut u64,
) -> Result<(), FileOpError> {
    let ft = meta.file_type();
    if ft.is_symlink() {
        copy_symlink(src, dest)?;
        *files += 1;
        return Ok(());
    }
    if ft.is_dir() {
        if !recursive {
            return Err(
                FileOpError::new("is_directory", format!("is a directory: {}", src.display()))
                    .with_path(src),
            );
        }
        fs::create_dir(dest).map_err(|e| FileOpError::from_io(dest, e))?;
        *dirs += 1;
        let _ = fs::set_permissions(dest, meta.permissions());
        let mut entries: Vec<_> = fs::read_dir(src)
            .map_err(|e| FileOpError::from_io(src, e))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| FileOpError::from_io(src, e))?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let name = entry.file_name();
            let child_src = src.join(&name);
            let child_dest = dest.join(&name);
            let child_meta =
                fs::symlink_metadata(&child_src).map_err(|e| FileOpError::from_io(&child_src, e))?;
            copy_inner(&child_src, &child_dest, &child_meta, true, files, dirs)?;
        }
        return Ok(());
    }
    let mut input = File::open(src).map_err(|e| FileOpError::from_io(src, e))?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dest)
        .map_err(|e| FileOpError::from_io(dest, e))?;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = input.read(&mut buf).map_err(|e| FileOpError::from_io(src, e))?;
        if n == 0 {
            break;
        }
        output
            .write_all(&buf[..n])
            .map_err(|e| FileOpError::from_io(dest, e))?;
    }
    let _ = fs::set_permissions(dest, meta.permissions());
    *files += 1;
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(src: &Path, dest: &Path) -> Result<(), FileOpError> {
    let target = fs::read_link(src).map_err(|e| FileOpError::from_io(src, e))?;
    std::os::unix::fs::symlink(target, dest).map_err(|e| FileOpError::from_io(dest, e))
}

#[cfg(not(unix))]
fn copy_symlink(src: &Path, dest: &Path) -> Result<(), FileOpError> {
    // On non-Unix, copy the link target's bytes without following links recursively.
    let meta = fs::metadata(src).map_err(|e| FileOpError::from_io(src, e))?;
    if meta.is_file() {
        fs::copy(src, dest).map_err(|e| FileOpError::from_io(dest, e))?;
        Ok(())
    } else {
        Err(FileOpError::new(
            "unsupported",
            format!("cannot copy symlink: {}", src.display()),
        )
        .with_path(src))
    }
}

/// Count entries without following symlinks. Returns `(item_count, symlink_count)`.
pub fn count_tree(path: &Path) -> Result<(u64, u64), FileOpError> {
    let meta = fs::symlink_metadata(path).map_err(|e| FileOpError::from_io(path, e))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok((1, if meta.file_type().is_symlink() { 1 } else { 0 }));
    }
    let mut items = 0u64;
    let mut symlinks = 0u64;
    count_dir(path, &mut items, &mut symlinks)?;
    Ok((items, symlinks))
}

fn count_dir(dir: &Path, items: &mut u64, symlinks: &mut u64) -> Result<(), FileOpError> {
    let entries = fs::read_dir(dir).map_err(|e| FileOpError::from_io(dir, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| FileOpError::from_io(dir, e))?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| FileOpError::from_io(&path, e))?;
        *items += 1;
        if meta.file_type().is_symlink() {
            *symlinks += 1;
        } else if meta.is_dir() {
            count_dir(&path, items, symlinks)?;
        }
    }
    Ok(())
}

/// Delete permanently. Never follows symlinks; symlinks are unlinked as links.
pub fn delete_entry(path: &Path) -> Result<u64, FileOpError> {
    let meta = fs::symlink_metadata(path).map_err(|e| FileOpError::from_io(path, e))?;
    let total = delete_inner(path, &meta)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        Ok(total)
    } else {
        // Directory itself is not counted; item_count counts its entries.
        Ok(total.saturating_sub(1))
    }
}

fn delete_inner(path: &Path, meta: &fs::Metadata) -> Result<u64, FileOpError> {
    if meta.file_type().is_symlink() || !meta.is_dir() {
        fs::remove_file(path).map_err(|e| FileOpError::from_io(path, e))?;
        return Ok(1);
    }
    let mut deleted = 1u64;
    let entries = fs::read_dir(path).map_err(|e| FileOpError::from_io(path, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| FileOpError::from_io(path, e))?;
        let child = entry.path();
        let child_meta = fs::symlink_metadata(&child).map_err(|e| FileOpError::from_io(&child, e))?;
        deleted += delete_inner(&child, &child_meta)?;
    }
    fs::remove_dir(path).map_err(|e| FileOpError::from_io(path, e))?;
    Ok(deleted)
}

/// Read at most `length` (capped at `MAX_RANGE_CHUNK`) bytes from `offset`.
/// Returns `(bytes, eof)`.
pub fn read_range_file(
    path: &Path,
    offset: u64,
    length: u64,
) -> Result<(Vec<u8>, bool), FileOpError> {
    let meta = fs::metadata(path).map_err(|e| FileOpError::from_io(path, e))?;
    if meta.is_dir() {
        return Err(
            FileOpError::new("is_directory", format!("is a directory: {}", path.display()))
                .with_path(path),
        );
    }
    let size = meta.len();
    if offset >= size {
        return Ok((Vec::new(), true));
    }
    let want = length.min(MAX_RANGE_CHUNK).min(size - offset) as usize;
    let mut file = File::open(path).map_err(|e| FileOpError::from_io(path, e))?;
    file.seek(SeekFrom::Start(offset))
        .map_err(|e| FileOpError::from_io(path, e))?;
    let mut data = vec![0u8; want];
    let mut read_total = 0usize;
    while read_total < want {
        let n = file
            .read(&mut data[read_total..])
            .map_err(|e| FileOpError::from_io(path, e))?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    data.truncate(read_total);
    let eof = offset + read_total as u64 >= size;
    Ok((data, eof))
}

// ---- chunked upload -------------------------------------------------------

fn validate_upload_id(upload_id: &str) -> Result<(), FileOpError> {
    if upload_id.is_empty()
        || upload_id.len() > 64
        || !upload_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(FileOpError::new(
            "invalid_request",
            format!("invalid upload_id: {upload_id:?}"),
        ));
    }
    Ok(())
}

/// Partial files are always clearly named `.<upload_id>.part` in the target
/// directory. They never use the target name until the upload is complete.
pub fn part_path(target: &Path, upload_id: &str) -> Result<PathBuf, FileOpError> {
    validate_upload_id(upload_id)?;
    let parent = target.parent().ok_or_else(|| {
        FileOpError::new("invalid_path", format!("path has no parent: {}", target.display()))
            .with_path(target)
    })?;
    Ok(parent.join(format!(".pilcrow-upload-{upload_id}.part")))
}

fn decode_base64(input: &str) -> Result<Vec<u8>, FileOpError> {
    let bytes = input.as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if bytes.len() % 4 != 0 {
        return Err(FileOpError::new("invalid_request", "invalid base64 length"));
    }
    fn val(c: u8) -> Option<u8> {
        match c {
            b'A'..=b'Z' => Some(c - b'A'),
            b'a'..=b'z' => Some(c - b'a' + 26),
            b'0'..=b'9' => Some(c - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().filter(|&&c| c == b'=').count();
        if pad > 2 || chunk[..4 - pad].iter().any(|&c| c == b'=') {
            return Err(FileOpError::new("invalid_request", "invalid base64 padding"));
        }
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            let v = if c == b'=' { 0 } else { val(c).ok_or_else(|| FileOpError::new("invalid_request", "invalid base64 character"))? };
            acc |= (v as u32) << (18 - 6 * i);
        }
        out.push((acc >> 16) as u8);
        if pad < 2 {
            out.push((acc >> 8) as u8);
        }
        if pad < 1 {
            out.push(acc as u8);
        }
    }
    Ok(out)
}

pub fn upload_start(
    upload_id: &str,
    path: &Path,
    total_size: u64,
    overwrite: bool,
) -> Result<(u64, bool, bool), FileOpError> {
    let part = part_path(path, upload_id)?;
    if !overwrite && fs::symlink_metadata(path).is_ok() {
        return Err(FileOpError::new(
            "already_exists",
            format!("destination already exists: {}", path.display()),
        )
        .with_path(path));
    }
    let parent = path.parent().ok_or_else(|| {
        FileOpError::new("invalid_path", format!("path has no parent: {}", path.display()))
            .with_path(path)
    })?;
    let pm = fs::metadata(parent).map_err(|e| FileOpError::from_io(parent, e))?;
    if !pm.is_dir() {
        return Err(
            FileOpError::new("not_directory", format!("not a directory: {}", parent.display()))
                .with_path(parent),
        );
    }
    let mut resumed = false;
    let mut restarted = false;
    let received = match fs::metadata(&part) {
        Ok(meta) if meta.is_file() && meta.len() <= total_size && meta.len() > 0 => {
            resumed = true;
            meta.len()
        }
        Ok(_) => {
            // Partial is larger than the declared total: restart honestly from zero.
            fs::remove_file(&part).map_err(|e| FileOpError::from_io(&part, e))?;
            restarted = true;
            0
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(FileOpError::from_io(&part, e)),
    };
    Ok((received, resumed, restarted))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UploadOutcome {
    Progress { received: u64, total: u64 },
    Done { size: u64 },
}

pub fn upload_chunk(
    upload_id: &str,
    path: &Path,
    offset: u64,
    total_size: u64,
    data: &[u8],
    last: bool,
) -> Result<UploadOutcome, FileOpError> {
    if data.len() > FILE_CHUNK_SIZE {
        return Err(FileOpError::new(
            "too_large",
            format!("chunk is {} bytes, limit {FILE_CHUNK_SIZE}", data.len()),
        ));
    }
    let part = part_path(path, upload_id)?;
    let current = match fs::metadata(&part) {
        Ok(m) if m.is_file() => m.len(),
        Ok(_) => {
            return Err(FileOpError::new(
                "invalid_state",
                format!("partial upload path is not a file: {}", part.display()),
            )
            .with_path(&part))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => 0,
        Err(e) => return Err(FileOpError::from_io(&part, e)),
    };
    if offset != current {
        let mut err = FileOpError::new(
            "offset_mismatch",
            format!(
                "upload offset mismatch for {}: got {offset}, expected {current}",
                path.display()
            ),
        )
        .with_path(path);
        err.expected_offset = Some(current);
        return Err(err);
    }
    let new_len = current
        .checked_add(data.len() as u64)
        .ok_or_else(|| FileOpError::new("too_large", "upload size overflow"))?;
    if new_len > total_size {
        return Err(FileOpError::new(
            "too_large",
            format!(
                "upload exceeds declared total size: {new_len} > {total_size} for {}",
                path.display()
            ),
        )
        .with_path(path));
    }
    let mut file = OpenOptions::new()
        .append(true)
        .create(true)
        .open(&part)
        .map_err(|e| FileOpError::from_io(&part, e))?;
    file.write_all(data)
        .map_err(|e| FileOpError::from_io(&part, e))?;
    file.flush().map_err(|e| FileOpError::from_io(&part, e))?;
    if !last {
        return Ok(UploadOutcome::Progress {
            received: new_len,
            total: total_size,
        });
    }
    if new_len != total_size {
        // Honest incomplete state: keep the .part file, never rename to target.
        return Err(FileOpError::new(
            "incomplete_upload",
            format!(
                "upload incomplete for {}: received {new_len} of {total_size} bytes; partial kept as {}",
                path.display(),
                part.display()
            ),
        )
        .with_path(path));
    }
    file.sync_all().map_err(|e| FileOpError::from_io(&part, e))?;
    drop(file);
    // Non-overwrite guard is enforced at start; at finish a racing existing target
    // is replaced only after sync so the target is always complete.
    if path.is_dir() {
        return Err(
            FileOpError::new("is_directory", format!("is a directory: {}", path.display()))
                .with_path(path),
        );
    }
    #[cfg(windows)]
    {
        if path.exists() {
            let _ = fs::remove_file(path);
        }
    }
    fs::rename(&part, path).map_err(|e| FileOpError::from_io(path, e))?;
    Ok(UploadOutcome::Done {
        size: new_len,
    })
}

pub fn upload_abort(upload_id: &str, path: &Path) -> Result<bool, FileOpError> {
    let part = part_path(path, upload_id)?;
    match fs::remove_file(&part) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(FileOpError::from_io(&part, e)),
    }
}

pub fn upload_status(
    upload_id: &str,
    path: &Path,
    total_size: u64,
) -> Result<(String, u64), FileOpError> {
    let part = part_path(path, upload_id)?;
    if let Ok(meta) = fs::metadata(&part) {
        if meta.is_file() {
            return Ok(("incomplete".to_string(), meta.len()));
        }
    }
    if let Ok(meta) = fs::metadata(path) {
        if meta.is_file() && (total_size == 0 || meta.len() == total_size) {
            return Ok(("complete".to_string(), meta.len()));
        }
    }
    Ok(("not_found".to_string(), 0))
}

// ---- folder zip (store method, streamed through temp file) ----------------

fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn dos_time(mtime_ms: u64) -> (u16, u16) {
    let secs = (mtime_ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let year = y.clamp(1980, 2107);
    let date = (((year - 1980) as u16) << 9) | ((m as u16) << 5) | (d as u16);
    let time = ((hour as u16) << 11) | ((min as u16) << 5) | ((sec as u16) / 2);
    (time, date)
}

struct ZipItem {
    name: String,
    abs: PathBuf,
    is_dir: bool,
    mtime_ms: u64,
}

struct ZipRecord {
    name: String,
    crc: u32,
    size: u32,
    offset: u32,
    time: u16,
    date: u16,
    is_dir: bool,
}

struct CountWriter<W: Write> {
    inner: W,
    count: u64,
}

impl<W: Write> Write for CountWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn collect_zip_items(
    dir: &Path,
    prefix: &str,
    items: &mut Vec<ZipItem>,
    skipped_symlinks: &mut u64,
) -> Result<(), FileOpError> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| FileOpError::from_io(dir, e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| FileOpError::from_io(dir, e))?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_string();
        let abs = entry.path();
        let meta = fs::symlink_metadata(&abs).map_err(|e| FileOpError::from_io(&abs, e))?;
        if meta.file_type().is_symlink() {
            // Never follow symlinks out of the folder into the zip.
            *skipped_symlinks += 1;
            continue;
        }
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if items.len() >= MAX_ZIP_ENTRIES {
            return Err(FileOpError::new(
                "too_large",
                format!("folder has too many entries for zip (limit {MAX_ZIP_ENTRIES})"),
            )
            .with_path(dir));
        }
        if meta.is_dir() {
            items.push(ZipItem {
                name: format!("{rel}/"),
                abs: abs.clone(),
                is_dir: true,
                mtime_ms: mtime_ms(&meta),
            });
            collect_zip_items(&abs, &rel, items, skipped_symlinks)?;
        } else if meta.is_file() {
            if meta.len() > u32::MAX as u64 {
                return Err(FileOpError::new(
                    "too_large",
                    format!("file too large for zip: {}", abs.display()),
                )
                .with_path(&abs));
            }
            items.push(ZipItem {
                name: rel,
                abs,
                is_dir: false,
                mtime_ms: mtime_ms(&meta),
            });
        }
    }
    Ok(())
}

/// Build a zip of `root` folder into `out_path` (store method, no compression).
/// Returns `(entry_count, skipped_symlinks)`.
pub fn build_zip(root: &Path, out_path: &Path) -> Result<(u64, u64), FileOpError> {
    let meta = fs::metadata(root).map_err(|e| FileOpError::from_io(root, e))?;
    if !meta.is_dir() {
        return Err(
            FileOpError::new("not_directory", format!("not a directory: {}", root.display()))
                .with_path(root),
        );
    }
    let mut items = Vec::new();
    let mut skipped_symlinks = 0u64;
    collect_zip_items(root, "", &mut items, &mut skipped_symlinks)?;
    if let Some(parent) = out_path.parent() {
        fs::create_dir_all(parent).map_err(|e| FileOpError::from_io(parent, e))?;
    }
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(out_path)
        .map_err(|e| FileOpError::from_io(out_path, e))?;
    let mut w = CountWriter {
        inner: BufWriter::new(file),
        count: 0,
    };
    let mut records: Vec<ZipRecord> = Vec::with_capacity(items.len());
    let mut buf = vec![0u8; 64 * 1024];
    for item in &items {
        let offset64 = w.count;
        if offset64 > u32::MAX as u64 {
            return Err(FileOpError::new("too_large", "zip output exceeds 4 GiB"));
        }
        let offset = offset64 as u32;
        let (time, date) = dos_time(item.mtime_ms);
        let name_bytes = item.name.as_bytes();
        let name_len = name_bytes.len() as u16;
        // Local file header: data descriptor flag (bit 3) + UTF-8 flag (bit 11).
        let flags: u16 = 0x0808;
        write_u32(&mut w, 0x0403_4b50)?;
        write_u16(&mut w, 20)?;
        write_u16(&mut w, flags)?;
        write_u16(&mut w, 0)?; // store
        write_u16(&mut w, time)?;
        write_u16(&mut w, date)?;
        write_u32(&mut w, 0)?; // crc in descriptor
        write_u32(&mut w, 0)?; // csize in descriptor
        write_u32(&mut w, 0)?; // usize in descriptor
        write_u16(&mut w, name_len)?;
        write_u16(&mut w, 0)?;
        write_bytes(&mut w, name_bytes)?;

        let mut crc = 0u32;
        let mut size = 0u32;
        if !item.is_dir {
            let mut input = File::open(&item.abs).map_err(|e| FileOpError::from_io(&item.abs, e))?;
            loop {
                let n = input
                    .read(&mut buf)
                    .map_err(|e| FileOpError::from_io(&item.abs, e))?;
                if n == 0 {
                    break;
                }
                crc = crc32_update(crc, &buf[..n]);
                write_bytes(&mut w, &buf[..n])?;
                size = size
                    .checked_add(n as u32)
                    .ok_or_else(|| FileOpError::new("too_large", "zip entry too large"))?;
            }
        }
        // Data descriptor.
        write_u32(&mut w, 0x0807_4b50)?;
        write_u32(&mut w, crc)?;
        write_u32(&mut w, size)?;
        write_u32(&mut w, size)?;
        records.push(ZipRecord {
            name: item.name.clone(),
            crc,
            size,
            offset,
            time,
            date,
            is_dir: item.is_dir,
        });
    }
    let central_start = w.count;
    if central_start > u32::MAX as u64 {
        return Err(FileOpError::new("too_large", "zip output exceeds 4 GiB"));
    }
    for rec in &records {
        let name_bytes = rec.name.as_bytes();
        write_u32(&mut w, 0x0201_4b50)?;
        write_u16(&mut w, 20)?; // version made by
        write_u16(&mut w, 20)?; // version needed
        write_u16(&mut w, 0x0808)?;
        write_u16(&mut w, 0)?;
        write_u16(&mut w, rec.time)?;
        write_u16(&mut w, rec.date)?;
        write_u32(&mut w, rec.crc)?;
        write_u32(&mut w, rec.size)?;
        write_u32(&mut w, rec.size)?;
        write_u16(&mut w, name_bytes.len() as u16)?;
        write_u16(&mut w, 0)?; // extra
        write_u16(&mut w, 0)?; // comment
        write_u16(&mut w, 0)?; // disk start
        write_u16(&mut w, 0)?; // internal attrs
        let external = if rec.is_dir { 0o40755u32 << 16 } else { 0o100644u32 << 16 };
        write_u32(&mut w, external)?;
        write_u32(&mut w, rec.offset)?;
        write_bytes(&mut w, name_bytes)?;
    }
    let central_size = (w.count - central_start) as u32;
    if records.len() > u16::MAX as usize {
        return Err(FileOpError::new("too_large", "too many zip entries"));
    }
    // End of central directory.
    write_u32(&mut w, 0x0605_4b50)?;
    write_u16(&mut w, 0)?;
    write_u16(&mut w, 0)?;
    write_u16(&mut w, records.len() as u16)?;
    write_u16(&mut w, records.len() as u16)?;
    write_u32(&mut w, central_size)?;
    write_u32(&mut w, central_start as u32)?;
    write_u16(&mut w, 0)?;
    w.flush().map_err(|e| FileOpError::from_io(out_path, e))?;
    Ok((items.len() as u64, skipped_symlinks))
}

fn write_u32<W: Write>(w: &mut W, v: u32) -> Result<(), FileOpError> {
    w.write_all(&v.to_le_bytes())
        .map_err(|e| FileOpError::new("io_error", format!("zip write failed: {e}")))
}
fn write_u16<W: Write>(w: &mut W, v: u16) -> Result<(), FileOpError> {
    w.write_all(&v.to_le_bytes())
        .map_err(|e| FileOpError::new("io_error", format!("zip write failed: {e}")))
}
fn write_bytes<W: Write>(w: &mut W, b: &[u8]) -> Result<(), FileOpError> {
    w.write_all(b)
        .map_err(|e| FileOpError::new("io_error", format!("zip write failed: {e}")))
}

// ---- connection-scoped message handling -----------------------------------

#[derive(Debug)]
pub enum FileOut {
    Text(NodeMessage),
    Binary(Vec<u8>),
}

pub struct FileConnection {
    state_dir: PathBuf,
    zips: HashMap<u32, PathBuf>,
}

impl FileConnection {
    pub fn new(state_dir: PathBuf) -> Self {
        Self {
            state_dir,
            zips: HashMap::new(),
        }
    }

    /// Remove any temp zip files created on this connection. Called on disconnect.
    pub fn cleanup(&mut self) {
        for (_, path) in self.zips.drain() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Remove stale zip temp files at node startup (no live connection owns them).
pub fn cleanup_zip_tmp(state_dir: &Path) -> Result<()> {
    let dir = state_dir.join("zip-tmp");
    if dir.exists() {
        fs::remove_dir_all(&dir)
            .map_err(|e| anyhow::anyhow!("{}", FileOpError::from_io(&dir, e).message))?;
    }
    Ok(())
}

pub fn is_file_message(msg: &PanelMessage) -> bool {
    matches!(
        msg,
        PanelMessage::FileList { .. }
            | PanelMessage::FileStat { .. }
            | PanelMessage::FileRead { .. }
            | PanelMessage::FileSave { .. }
            | PanelMessage::FileCreate { .. }
            | PanelMessage::FileRename { .. }
            | PanelMessage::FileMove { .. }
            | PanelMessage::FileCopy { .. }
            | PanelMessage::FileDelete { .. }
            | PanelMessage::FileReadRange { .. }
            | PanelMessage::FileZipStart { .. }
            | PanelMessage::FileZipRange { .. }
            | PanelMessage::FileZipClose { .. }
            | PanelMessage::FileUploadStart { .. }
            | PanelMessage::FileUploadChunk { .. }
            | PanelMessage::FileUploadAbort { .. }
            | PanelMessage::FileUploadStatus { .. }
    )
}

fn file_error_out(
    request_id: Option<String>,
    transfer_id: Option<u32>,
    err: FileOpError,
) -> FileOut {
    FileOut::Text(NodeMessage::FileError {
        request_id,
        transfer_id,
        path: err.path,
        code: err.code,
        message: err.message,
        expected_offset: err.expected_offset,
    })
}

pub fn handle_file_message(msg: PanelMessage, conn: &mut FileConnection) -> Vec<FileOut> {
    let mut out = Vec::new();
    match msg {
        PanelMessage::FileList {
            request_id,
            path,
            offset,
            limit,
            sort,
            order,
            hidden,
            search,
        } => {
            let result = (|| {
                let guarded = guard_path(&path)?;
                let listed = list_dir(
                    &guarded,
                    offset,
                    limit,
                    if sort.is_empty() { "name" } else { &sort },
                    if order.is_empty() { "asc" } else { &order },
                    hidden,
                    search.as_deref(),
                )?;
                Ok::<_, FileOpError>((path_to_string(&guarded), listed))
            })();
            match result {
                Ok((guarded_str, (entries, total, more))) => out.push(FileOut::Text(
                    NodeMessage::FileListResult {
                        request_id,
                        path: guarded_str,
                        entries,
                        offset,
                        limit: if limit == 0 {
                            DEFAULT_LIST_LIMIT
                        } else {
                            limit.min(MAX_LIST_LIMIT)
                        },
                        total,
                        has_more: more,
                        truncated: more && total > MAX_LIST_SCAN as u64,
                    },
                )),
                Err(e) => out.push(file_error_out(request_id, None, e)),
            }
        }
        PanelMessage::FileStat { request_id, path } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => match stat_path(&guarded) {
                Ok((size, mtime, kind, hidden, is_symlink)) => {
                    out.push(FileOut::Text(NodeMessage::FileStatResult {
                        request_id,
                        path: path_to_string(&guarded),
                        size,
                        mtime_ms: mtime,
                        kind,
                        hidden,
                        is_symlink,
                    }))
                }
                Err(e) => out.push(file_error_out(request_id, None, e)),
            },
        },
        PanelMessage::FileRead { request_id, path } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => match read_text(&guarded) {
                Ok((content, mtime, hash, size)) => {
                    out.push(FileOut::Text(NodeMessage::FileReadResult {
                        request_id,
                        path: path_to_string(&guarded),
                        content,
                        mtime_ms: mtime,
                        hash,
                        size,
                    }))
                }
                Err(e) => out.push(file_error_out(request_id, None, e)),
            },
        },
        PanelMessage::FileSave {
            request_id,
            path,
            content,
            expected_mtime_ms,
            expected_hash,
            force,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => {
                if content.len() as u64 > MAX_TEXT_BYTES {
                    out.push(file_error_out(
                        request_id,
                        None,
                        FileOpError::new(
                            "too_large",
                            format!(
                                "save content is {} bytes, limit {MAX_TEXT_BYTES}: {}",
                                content.len(),
                                guarded.display()
                            ),
                        )
                        .with_path(&guarded),
                    ));
                } else {
                    match save_text(
                        &guarded,
                        &content,
                        expected_mtime_ms,
                        expected_hash.as_deref(),
                        force,
                    ) {
                        Ok((mtime, hash, size)) => {
                            out.push(FileOut::Text(NodeMessage::FileSaveResult {
                                request_id,
                                path: path_to_string(&guarded),
                                mtime_ms: mtime,
                                hash,
                                size,
                            }))
                        }
                        Err(e) => out.push(file_error_out(request_id, None, e)),
                    }
                }
            }
        },
        PanelMessage::FileCreate {
            request_id,
            path,
            kind,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => match create_entry(&guarded, &kind) {
                Ok(()) => out.push(FileOut::Text(NodeMessage::FileCreateResult {
                    request_id,
                    path: path_to_string(&guarded),
                    kind,
                })),
                Err(e) => out.push(file_error_out(request_id, None, e)),
            },
        },
        PanelMessage::FileRename {
            request_id,
            path,
            new_name,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => match rename_entry(&guarded, &new_name) {
                Ok(dest) => out.push(FileOut::Text(NodeMessage::FileRenameResult {
                    request_id,
                    path: path_to_string(&guarded),
                    new_path: path_to_string(&dest),
                })),
                Err(e) => out.push(file_error_out(request_id, None, e)),
            },
        },
        PanelMessage::FileMove {
            request_id,
            src,
            dest,
        } => match (guard_path(&src), guard_path(&dest)) {
            (Ok(gs), Ok(gd)) => match move_entry(&gs, &gd) {
                Ok(()) => out.push(FileOut::Text(NodeMessage::FileMoveResult {
                    request_id,
                    src: path_to_string(&gs),
                    dest: path_to_string(&gd),
                })),
                Err(e) => out.push(file_error_out(request_id, None, e)),
            },
            (Err(e), _) | (_, Err(e)) => out.push(file_error_out(request_id, None, e)),
        },
        PanelMessage::FileCopy {
            request_id,
            src,
            dest,
            recursive,
        } => match (guard_path(&src), guard_path(&dest)) {
            (Ok(gs), Ok(gd)) => match copy_entry(&gs, &gd, recursive) {
                Ok((copied_files, copied_dirs)) => {
                    out.push(FileOut::Text(NodeMessage::FileCopyResult {
                        request_id,
                        src: path_to_string(&gs),
                        dest: path_to_string(&gd),
                        copied_files,
                        copied_dirs,
                    }))
                }
                Err(e) => out.push(file_error_out(request_id, None, e)),
            },
            (Err(e), _) | (_, Err(e)) => out.push(file_error_out(request_id, None, e)),
        },
        PanelMessage::FileDelete {
            request_id,
            path,
            recursive,
            confirm,
            follow_symlinks,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => {
                let result = (|| -> Result<Vec<FileOut>, FileOpError> {
                    let meta = fs::symlink_metadata(&guarded)
                        .map_err(|e| FileOpError::from_io(&guarded, e))?;
                    if meta.is_dir() && !meta.file_type().is_symlink() && !recursive {
                        return Err(FileOpError::new(
                            "is_directory",
                            format!(
                                "is a directory, set recursive=true to delete: {}",
                                guarded.display()
                            ),
                        )
                        .with_path(&guarded));
                    }
                    let (item_count, symlink_count) = count_tree(&guarded)?;
                    if !confirm {
                        return Ok(vec![FileOut::Text(NodeMessage::FileDeletePreview {
                            request_id: request_id.clone(),
                            path: path_to_string(&guarded),
                            item_count,
                            symlink_count,
                            requires_confirm: true,
                        })]);
                    }
                    // Symlinks are never followed out of the delete tree, even with
                    // the explicit warning flag: symlinks are unlinked as links and
                    // the flag makes the node report how many were present.
                    let not_followed = if follow_symlinks { symlink_count } else { 0 };
                    let deleted = delete_entry(&guarded)?;
                    Ok(vec![FileOut::Text(NodeMessage::FileDeleteResult {
                        request_id: request_id.clone(),
                        path: path_to_string(&guarded),
                        deleted_count: deleted,
                        symlinks_not_followed: not_followed,
                    })])
                })();
                match result {
                    Ok(frames) => out.extend(frames),
                    Err(e) => out.push(file_error_out(request_id, None, e)),
                }
            }
        },
        PanelMessage::FileReadRange {
            transfer_id,
            path,
            offset,
            length,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(None, Some(transfer_id), e)),
            Ok(guarded) => match read_range_file(&guarded, offset, length) {
                Ok((data, eof)) => {
                    out.push(FileOut::Text(NodeMessage::FileRangeData {
                        transfer_id,
                        offset,
                        bytes: data.len() as u32,
                        eof,
                    }));
                    out.push(FileOut::Binary(encode_file_frame(transfer_id, 0, &data)));
                }
                Err(e) => out.push(file_error_out(None, Some(transfer_id), e)),
            },
        },
        PanelMessage::FileZipStart {
            request_id,
            transfer_id,
            path,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => {
                if let Some(old) = conn.zips.remove(&transfer_id) {
                    let _ = fs::remove_file(old);
                }
                let dir = conn.state_dir.join("zip-tmp");
                let tmp = dir.join(format!("zip-{}-{}-{}.zip", transfer_id, std::process::id(), now_ms()));
                match build_zip(&guarded, &tmp) {
                    Ok((entry_count, _skipped)) => match fs::metadata(&tmp) {
                        Ok(meta) => {
                            conn.zips.insert(transfer_id, tmp);
                            out.push(FileOut::Text(NodeMessage::FileZipReady {
                                request_id,
                                transfer_id,
                                path: path_to_string(&guarded),
                                size: meta.len(),
                                entry_count,
                            }));
                        }
                        Err(e) => {
                            let _ = fs::remove_file(&tmp);
                            out.push(file_error_out(
                                request_id,
                                Some(transfer_id),
                                FileOpError::from_io(&tmp, e),
                            ));
                        }
                    },
                    Err(e) => {
                        let _ = fs::remove_file(&tmp);
                        out.push(file_error_out(request_id, None, e));
                    }
                }
            }
        },
        PanelMessage::FileZipRange {
            transfer_id,
            chunk_id,
            offset,
            length,
        } => match conn.zips.get(&transfer_id).cloned() {
            None => out.push(file_error_out(
                None,
                Some(chunk_id),
                FileOpError::new("not_found", format!("zip transfer {transfer_id} not found")),
            )),
            Some(tmp) => match read_range_file(&tmp, offset, length) {
                Ok((data, eof)) => {
                    out.push(FileOut::Text(NodeMessage::FileRangeData {
                        transfer_id: chunk_id,
                        offset,
                        bytes: data.len() as u32,
                        eof,
                    }));
                    out.push(FileOut::Binary(encode_file_frame(chunk_id, 0, &data)));
                }
                Err(e) => out.push(file_error_out(None, Some(chunk_id), e)),
            },
        },
        PanelMessage::FileZipClose { transfer_id } => {
            if let Some(tmp) = conn.zips.remove(&transfer_id) {
                let _ = fs::remove_file(tmp);
            }
        }
        PanelMessage::FileUploadStart {
            request_id,
            upload_id,
            path,
            total_size,
            overwrite,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => match upload_start(&upload_id, &guarded, total_size, overwrite) {
                Ok((received, resumed, restarted)) => {
                    out.push(FileOut::Text(NodeMessage::FileUploadStarted {
                        request_id,
                        upload_id,
                        path: path_to_string(&guarded),
                        total_size,
                        received_bytes: received,
                        resumed,
                        restarted,
                    }))
                }
                Err(e) => out.push(file_error_out(request_id, None, e)),
            },
        },
        PanelMessage::FileUploadChunk {
            request_id,
            upload_id,
            path,
            offset,
            total_size,
            data_b64,
            last,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => match decode_base64(&data_b64) {
                Err(e) => out.push(file_error_out(request_id, None, e)),
                Ok(data) => match upload_chunk(&upload_id, &guarded, offset, total_size, &data, last) {
                    Ok(UploadOutcome::Progress { received, total }) => {
                        out.push(FileOut::Text(NodeMessage::FileUploadProgress {
                            request_id,
                            upload_id,
                            received_bytes: received,
                            total_size: total,
                            complete: false,
                        }))
                    }
                    Ok(UploadOutcome::Done { size }) => {
                        out.push(FileOut::Text(NodeMessage::FileUploadDone {
                            request_id,
                            upload_id,
                            path: path_to_string(&guarded),
                            size,
                        }))
                    }
                    Err(e) => out.push(file_error_out(request_id, None, e)),
                },
            },
        },
        PanelMessage::FileUploadAbort {
            request_id,
            upload_id,
            path,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => match upload_abort(&upload_id, &guarded) {
                Ok(existed) => out.push(FileOut::Text(NodeMessage::FileUploadAborted {
                    request_id,
                    upload_id,
                    aborted: true,
                    existed,
                })),
                Err(e) => out.push(file_error_out(request_id, None, e)),
            },
        },
        PanelMessage::FileUploadStatus {
            request_id,
            upload_id,
            path,
            total_size,
        } => match guard_path(&path) {
            Err(e) => out.push(file_error_out(request_id, None, e)),
            Ok(guarded) => match upload_status(&upload_id, &guarded, total_size) {
                Ok((state, received)) => {
                    out.push(FileOut::Text(NodeMessage::FileUploadStatusResult {
                        request_id,
                        upload_id,
                        path: path_to_string(&guarded),
                        state,
                        received_bytes: received,
                        total_size,
                    }))
                }
                Err(e) => out.push(file_error_out(request_id, None, e)),
            },
        },
        _ => out.push(FileOut::Text(NodeMessage::FileError {
            request_id: None,
            transfer_id: None,
            path: None,
            code: "invalid_request".into(),
            message: "not a file message".into(),
            expected_offset: None,
        })),
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::decode_file_frame;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "pilcrow-files-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn s(p: &Path) -> String {
        p.to_string_lossy().to_string()
    }

    fn text_msgs(outs: Vec<FileOut>) -> Vec<NodeMessage> {
        outs.into_iter()
            .filter_map(|o| match o {
                FileOut::Text(m) => Some(m),
                FileOut::Binary(_) => None,
            })
            .collect()
    }

    fn error_of(outs: Vec<NodeMessage>) -> (String, String, Option<String>, Option<u64>) {
        for m in outs {
            if let NodeMessage::FileError {
                code,
                message,
                path,
                expected_offset,
                ..
            } = m
            {
                return (code, message, path, expected_offset);
            }
        }
        panic!("no FileError in result");
    }

    fn req_id(id: &str) -> Option<String> {
        Some(id.to_string())
    }

    fn list_req(path: &Path, offset: u32, limit: u32) -> PanelMessage {
        PanelMessage::FileList {
            request_id: req_id("list"),
            path: s(path),
            offset,
            limit,
            sort: "name".into(),
            order: "asc".into(),
            hidden: false,
            search: None,
        }
    }

    #[test]
    fn crud_create_list_read_save_rename_move_copy_delete() {
        let root = temp_root("crud");
        let _cleanup = Cleanup(root.clone());
        let mut conn = FileConnection::new(root.join("state"));

        // Create folder and file.
        let outs = handle_file_message(
            PanelMessage::FileCreate {
                request_id: req_id("c1"),
                path: s(&root.join("notes")),
                kind: "folder".into(),
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileCreateResult { kind, .. }] if kind == "folder"
        ));
        let file = root.join("notes").join("a.txt");
        let outs = handle_file_message(
            PanelMessage::FileCreate {
                request_id: req_id("c2"),
                path: s(&file),
                kind: "file".into(),
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileCreateResult { .. }]
        ));
        assert_eq!(fs::read_to_string(&file).unwrap(), "");

        // Duplicate create fails cleanly.
        let outs = handle_file_message(
            PanelMessage::FileCreate {
                request_id: req_id("c3"),
                path: s(&file),
                kind: "file".into(),
            },
            &mut conn,
        );
        assert_eq!(error_of(text_msgs(outs)).0, "already_exists");

        // Read empty text.
        let outs = handle_file_message(
            PanelMessage::FileRead {
                request_id: req_id("r1"),
                path: s(&file),
            },
            &mut conn,
        );
        let (mtime, hash) = match &text_msgs(outs)[0] {
            NodeMessage::FileReadResult {
                content,
                mtime_ms,
                hash,
                ..
            } => {
                assert_eq!(content, "");
                (*mtime_ms, hash.clone())
            }
            other => panic!("unexpected {other:?}"),
        };

        // Save with conflict token.
        let outs = handle_file_message(
            PanelMessage::FileSave {
                request_id: req_id("s1"),
                path: s(&file),
                content: "hello pilcrow".into(),
                expected_mtime_ms: Some(mtime),
                expected_hash: Some(hash),
                force: false,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileSaveResult { size: 13, .. }]
        ));
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello pilcrow");

        // List.
        let outs = handle_file_message(list_req(&root.join("notes"), 0, 100), &mut conn);
        match &text_msgs(outs)[0] {
            NodeMessage::FileListResult {
                entries, total, ..
            } => {
                assert_eq!(*total, 1);
                assert_eq!(entries[0].name, "a.txt");
                assert_eq!(entries[0].kind, "file");
                assert_eq!(entries[0].size, 13);
            }
            other => panic!("unexpected {other:?}"),
        }

        // Rename.
        let outs = handle_file_message(
            PanelMessage::FileRename {
                request_id: req_id("rn"),
                path: s(&file),
                new_name: "b.txt".into(),
            },
            &mut conn,
        );
        match &text_msgs(outs)[0] {
            NodeMessage::FileRenameResult { new_path, .. } => {
                assert!(new_path.ends_with("b.txt"));
            }
            other => panic!("unexpected {other:?}"),
        }
        let renamed = root.join("notes").join("b.txt");
        assert!(renamed.exists());
        assert!(!file.exists());

        // Move into a new subfolder.
        fs::create_dir(root.join("archive")).unwrap();
        let moved = root.join("archive").join("b.txt");
        let outs = handle_file_message(
            PanelMessage::FileMove {
                request_id: req_id("mv"),
                src: s(&renamed),
                dest: s(&moved),
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileMoveResult { .. }]
        ));
        assert!(moved.exists());

        // Copy file.
        let copied = root.join("archive").join("b-copy.txt");
        let outs = handle_file_message(
            PanelMessage::FileCopy {
                request_id: req_id("cp"),
                src: s(&moved),
                dest: s(&copied),
                recursive: false,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileCopyResult { copied_files: 1, copied_dirs: 0, .. }]
        ));
        assert_eq!(fs::read_to_string(&copied).unwrap(), "hello pilcrow");

        // Recursive copy of folder.
        let copied_dir = root.join("archive-copy");
        let outs = handle_file_message(
            PanelMessage::FileCopy {
                request_id: req_id("cp2"),
                src: s(&root.join("archive")),
                dest: s(&copied_dir),
                recursive: true,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileCopyResult { copied_files: 2, copied_dirs: 1, .. }]
        ));
        assert_eq!(
            fs::read_to_string(copied_dir.join("b.txt")).unwrap(),
            "hello pilcrow"
        );

        // Delete preview then confirm.
        let target = root.join("archive").join("b.txt");
        let outs = handle_file_message(
            PanelMessage::FileDelete {
                request_id: req_id("d1"),
                path: s(&target),
                recursive: false,
                confirm: false,
                follow_symlinks: false,
            },
            &mut conn,
        );
        match &text_msgs(outs)[0] {
            NodeMessage::FileDeletePreview {
                item_count: 1,
                requires_confirm: true,
                ..
            } => {}
            other => panic!("unexpected {other:?}"),
        }
        assert!(target.exists(), "preview must not delete");
        let outs = handle_file_message(
            PanelMessage::FileDelete {
                request_id: req_id("d2"),
                path: s(&target),
                recursive: false,
                confirm: true,
                follow_symlinks: false,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileDeleteResult { deleted_count: 1, .. }]
        ));
        assert!(!target.exists());
    }

    #[test]
    fn list_pagination_hidden_sort_and_search() {
        let root = temp_root("list");
        let _cleanup = Cleanup(root.clone());
        fs::write(root.join("alpha.txt"), "aaaa").unwrap();
        fs::write(root.join("beta.txt"), "bb").unwrap();
        fs::write(root.join("gamma.txt"), "gggggg").unwrap();
        fs::write(root.join(".secret"), "hidden").unwrap();
        fs::create_dir(root.join("zdir")).unwrap();

        // Hidden off by default.
        let (page, total, more) =
            list_dir(&root, 0, 2, "name", "asc", false, None).unwrap();
        assert_eq!(total, 4);
        assert_eq!(page.len(), 2);
        assert!(more);
        assert_eq!(page[0].name, "alpha.txt");
        assert_eq!(page[1].name, "beta.txt");

        // Second page.
        let (page2, _, more2) =
            list_dir(&root, 2, 2, "name", "asc", false, None).unwrap();
        assert_eq!(page2.len(), 2);
        assert!(!more2);

        // Hidden toggle on.
        let (all_hidden, total_hidden, _) =
            list_dir(&root, 0, 100, "name", "asc", true, None).unwrap();
        assert_eq!(total_hidden, 5);
        assert!(all_hidden.iter().any(|e| e.name == ".secret" && e.hidden));

        // Search by name within folder.
        let (found, total_found, _) =
            list_dir(&root, 0, 100, "name", "asc", false, Some("et")).unwrap();
        assert_eq!(total_found, 1);
        assert_eq!(found[0].name, "beta.txt");

        // Sort by size descending.
        let (sized, _, _) = list_dir(&root, 0, 100, "size", "desc", false, None).unwrap();
        let names: Vec<&str> = sized.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names[0], "gamma.txt");
        assert_eq!(names[1], "alpha.txt");
        assert_eq!(names[2], "beta.txt");
        assert_eq!(names[3], "zdir");
        // Directories report size 0 and metadata type dir.
        let dir_entry = sized.iter().find(|e| e.name == "zdir").unwrap();
        assert_eq!(dir_entry.kind, "dir");
        assert_eq!(dir_entry.size, 0);
    }

    #[test]
    fn path_traversal_guard_rejects_bad_paths() {
        assert_eq!(guard_path("relative/path").unwrap_err().code, "invalid_path");
        assert_eq!(guard_path("").unwrap_err().code, "invalid_path");
        let nul = format!("/tmp/bad\0name");
        assert_eq!(guard_path(&nul).unwrap_err().code, "invalid_path");
        let traversal = "/tmp/pilcrow/../etc/passwd";
        let err = guard_path(traversal).unwrap_err();
        assert_eq!(err.code, "path_traversal");
        assert!(err.message.contains("path traversal"));
        assert_eq!(
            guard_path("/tmp/ok/./file").unwrap(),
            PathBuf::from("/tmp/ok/./file")
        );

        // Every operation goes through the guard.
        let root = temp_root("traversal");
        let _cleanup = Cleanup(root.clone());
        let mut conn = FileConnection::new(root.join("state"));
        let bad = format!("{}/../escape", s(&root));
        for msg in [
            PanelMessage::FileList {
                request_id: req_id("t1"),
                path: bad.clone(),
                offset: 0,
                limit: 10,
                sort: "name".into(),
                order: "asc".into(),
                hidden: false,
                search: None,
            },
            PanelMessage::FileStat {
                request_id: req_id("t2"),
                path: bad.clone(),
            },
            PanelMessage::FileRead {
                request_id: req_id("t3"),
                path: bad.clone(),
            },
            PanelMessage::FileCreate {
                request_id: req_id("t4"),
                path: bad.clone(),
                kind: "file".into(),
            },
        ] {
            let errs = error_of(text_msgs(handle_file_message(msg, &mut conn)));
            assert_eq!(errs.0, "path_traversal");
        }

        // Copy/move destination inside source is rejected.
        let src = root.join("srcdir");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("x.txt"), "x").unwrap();
        let inside = src.join("nested");
        assert_eq!(
            copy_entry(&src, &inside, true).unwrap_err().code,
            "invalid_destination"
        );
        assert_eq!(
            move_entry(&src, &inside).unwrap_err().code,
            "invalid_destination"
        );
        let err = error_of(text_msgs(handle_file_message(
            PanelMessage::FileCopy {
                request_id: req_id("t5"),
                src: format!("{}/../escape", s(&root)),
                dest: s(&root.join("dest")),
                recursive: true,
            },
            &mut conn,
        )));
        assert_eq!(err.0, "path_traversal");
    }

    #[test]
    fn atomic_save_and_conflict_detection() {
        let root = temp_root("save");
        let _cleanup = Cleanup(root.clone());
        let file = root.join("config.txt");
        fs::write(&file, "one").unwrap();
        let (content, mtime, hash, _) = read_text(&file).unwrap();
        assert_eq!(content, "one");

        // Save with matching token is atomic and leaves no temp files.
        let (new_mtime, new_hash, size) =
            save_text(&file, "two", Some(mtime), Some(&hash), false).unwrap();
        assert_eq!(size, 3);
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        assert_ne!(new_hash, hash);
        let leftovers: Vec<String> = fs::read_dir(&root)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .filter(|n| n.contains("pilcrow-save"))
            .collect();
        assert!(leftovers.is_empty(), "temp save files left: {leftovers:?}");

        // Disk changes underneath the editor.
        std::thread::sleep(std::time::Duration::from_millis(10));
        fs::write(&file, "changed on disk").unwrap();
        let err = save_text(&file, "three", Some(new_mtime), Some(&new_hash), false).unwrap_err();
        assert_eq!(err.code, "conflict");
        assert!(err.message.contains("changed on disk"));
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "changed on disk",
            "conflict must not overwrite"
        );

        // Wrong hash with right mtime still conflicts.
        let (_, cur_mtime, _, _) = read_text(&file).unwrap();
        let err = save_text(&file, "three", Some(cur_mtime), Some("deadbeef"), false).unwrap_err();
        assert_eq!(err.code, "conflict");
        assert_eq!(fs::read_to_string(&file).unwrap(), "changed on disk");

        // Saving over an existing file without any token conflicts.
        let err = save_text(&file, "three", None, None, false).unwrap_err();
        assert_eq!(err.code, "conflict");

        // File deleted on disk while token expects it: conflict, not silent recreate.
        fs::remove_file(&file).unwrap();
        let err = save_text(&file, "three", Some(cur_mtime), Some(&new_hash), false).unwrap_err();
        assert_eq!(err.code, "conflict");

        // Force saves explicitly.
        let (_, forced_hash, _) =
            save_text(&file, "forced", Some(1), Some("wrong"), true).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "forced");
        let (_, _, current_hash, _) = read_text(&file).unwrap();
        assert_eq!(forced_hash, current_hash);

        // Save content over the editor cap is rejected with too_large.
        let big = "x".repeat(MAX_TEXT_BYTES as usize + 1);
        let err = save_text(&root.join("big.txt"), &big, None, None, false).unwrap_err();
        assert_eq!(err.code, "too_large");
        // read_text over cap is rejected too.
        fs::write(&root.join("bigfile.txt"), &big).unwrap();
        let err = read_text(&root.join("bigfile.txt")).unwrap_err();
        assert_eq!(err.code, "too_large");
        assert!(err.message.contains("bigfile.txt"));
    }

    #[test]
    fn range_read_streams_offsets_with_bounded_chunks() {
        let root = temp_root("range");
        let _cleanup = Cleanup(root.clone());
        let file = root.join("blob.bin");
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        fs::write(&file, &data).unwrap();

        let (chunk, eof) = read_range_file(&file, 0, 100).unwrap();
        assert_eq!(chunk, data[0..100]);
        assert!(!eof);

        // Seek near the end (like a video seek).
        let (chunk, eof) = read_range_file(&file, 900, 500).unwrap();
        assert_eq!(chunk, data[900..1000]);
        assert!(eof);

        let (chunk, eof) = read_range_file(&file, 1000, 10).unwrap();
        assert!(chunk.is_empty());
        assert!(eof);

        // Chunk size is capped regardless of requested length.
        let big = root.join("big.bin");
        let big_data = vec![7u8; (MAX_RANGE_CHUNK + 10) as usize];
        fs::write(&big, &big_data).unwrap();
        let (chunk, eof) = read_range_file(&big, 0, MAX_RANGE_CHUNK * 2).unwrap();
        assert_eq!(chunk.len(), MAX_RANGE_CHUNK as usize);
        assert!(!eof);
        let (rest, eof) = read_range_file(&big, MAX_RANGE_CHUNK, MAX_RANGE_CHUNK).unwrap();
        assert_eq!(rest.len(), 10);
        assert!(eof);

        // Message form returns metadata text + one binary frame in order.
        let mut conn = FileConnection::new(root.join("state"));
        let outs = handle_file_message(
            PanelMessage::FileReadRange {
                transfer_id: 42,
                path: s(&file),
                offset: 10,
                length: 25,
            },
            &mut conn,
        );
        assert_eq!(outs.len(), 2);
        match &outs[0] {
            FileOut::Text(NodeMessage::FileRangeData {
                transfer_id,
                offset,
                bytes,
                eof,
            }) => {
                assert_eq!((*transfer_id, *offset, *bytes, *eof), (42, 10, 25, false));
            }
            other => panic!("unexpected {other:?}"),
        }
        match &outs[1] {
            FileOut::Binary(bytes) => {
                let frame = decode_file_frame(bytes).unwrap();
                assert_eq!(frame.transfer_id, 42);
                assert_eq!(frame.seq, 0);
                assert_eq!(frame.payload, data[10..35]);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn recursive_delete_returns_count_first_and_requires_confirm() {
        let root = temp_root("delete");
        let _cleanup = Cleanup(root.clone());
        let folder = root.join("tree");
        fs::create_dir_all(folder.join("nested")).unwrap();
        fs::write(folder.join("one.txt"), "1").unwrap();
        fs::write(folder.join("two.txt"), "2").unwrap();
        fs::write(folder.join("nested").join("three.txt"), "3").unwrap();
        let mut conn = FileConnection::new(root.join("state"));

        // Not recursive: clean error, no delete.
        let outs = handle_file_message(
            PanelMessage::FileDelete {
                request_id: req_id("d0"),
                path: s(&folder),
                recursive: false,
                confirm: true,
                follow_symlinks: false,
            },
            &mut conn,
        );
        assert_eq!(error_of(text_msgs(outs)).0, "is_directory");
        assert!(folder.exists());

        // Preview counts every item (2 files + nested dir + file in nested = 4).
        let outs = handle_file_message(
            PanelMessage::FileDelete {
                request_id: req_id("d1"),
                path: s(&folder),
                recursive: true,
                confirm: false,
                follow_symlinks: false,
            },
            &mut conn,
        );
        match &text_msgs(outs)[0] {
            NodeMessage::FileDeletePreview {
                item_count: 4,
                symlink_count: 0,
                requires_confirm: true,
                ..
            } => {}
            other => panic!("unexpected {other:?}"),
        }
        assert!(folder.exists(), "preview must not delete");

        // Confirm deletes recursively and reports deleted count.
        let outs = handle_file_message(
            PanelMessage::FileDelete {
                request_id: req_id("d2"),
                path: s(&folder),
                recursive: true,
                confirm: true,
                follow_symlinks: false,
            },
            &mut conn,
        );
        match &text_msgs(outs)[0] {
            NodeMessage::FileDeleteResult {
                deleted_count: 4,
                symlinks_not_followed: 0,
                ..
            } => {}
            other => panic!("unexpected {other:?}"),
        }
        assert!(!folder.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_delete_guard_never_deletes_outside_target() {
        use std::os::unix::fs::symlink;
        let root = temp_root("symlink");
        let _cleanup = Cleanup(root.clone());
        let outside = root.join("outside");
        fs::create_dir(&outside).unwrap();
        let victim = outside.join("victim.txt");
        fs::write(&victim, "do not delete").unwrap();

        let folder = root.join("target");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("inside.txt"), "inside").unwrap();
        symlink(&outside, folder.join("link-dir")).unwrap();
        symlink(&victim, folder.join("link-file")).unwrap();
        let mut conn = FileConnection::new(root.join("state"));

        // Preview counts the symlinks without descending into them.
        let outs = handle_file_message(
            PanelMessage::FileDelete {
                request_id: req_id("p1"),
                path: s(&folder),
                recursive: true,
                confirm: false,
                follow_symlinks: false,
            },
            &mut conn,
        );
        match &text_msgs(outs)[0] {
            NodeMessage::FileDeletePreview {
                item_count: 3,
                symlink_count: 2,
                ..
            } => {}
            other => panic!("unexpected {other:?}"),
        }

        // Default delete removes links themselves, never the outside victim.
        let outs = handle_file_message(
            PanelMessage::FileDelete {
                request_id: req_id("d1"),
                path: s(&folder),
                recursive: true,
                confirm: true,
                follow_symlinks: false,
            },
            &mut conn,
        );
        match &text_msgs(outs)[0] {
            NodeMessage::FileDeleteResult {
                deleted_count: 3,
                symlinks_not_followed: 0,
                ..
            } => {}
            other => panic!("unexpected {other:?}"),
        }
        assert!(!folder.exists());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "do not delete");
        assert!(outside.exists());

        // Explicit warning flag still does not follow links out of the tree; it
        // reports how many links were present and left as links.
        let folder2 = root.join("target2");
        fs::create_dir_all(&folder2).unwrap();
        symlink(&outside, folder2.join("link-dir")).unwrap();
        let outs = handle_file_message(
            PanelMessage::FileDelete {
                request_id: req_id("d2"),
                path: s(&folder2),
                recursive: true,
                confirm: true,
                follow_symlinks: true,
            },
            &mut conn,
        );
        match &text_msgs(outs)[0] {
            NodeMessage::FileDeleteResult {
                deleted_count: 1,
                symlinks_not_followed: 1,
                ..
            } => {}
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(fs::read_to_string(&victim).unwrap(), "do not delete");

        // Deleting a symlink path directly unlinks only the link.
        let link = root.join("direct-link");
        symlink(&victim, &link).unwrap();
        let (items, links) = count_tree(&link).unwrap();
        assert_eq!((items, links), (1, 1));
        assert_eq!(delete_entry(&link).unwrap(), 1);
        assert!(!link.exists());
        assert!(victim.exists());
    }

    fn b64(data: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
            let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 63) as usize] as char);
            out.push(TABLE[((n >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    #[test]
    fn chunked_upload_resume_restart_and_interrupted_honesty() {
        let root = temp_root("upload");
        let _cleanup = Cleanup(root.clone());
        let mut conn = FileConnection::new(root.join("state"));
        let target = root.join("uploaded.bin");
        let data = b"hello world";
        let total = data.len() as u64;

        // Start fresh.
        let outs = handle_file_message(
            PanelMessage::FileUploadStart {
                request_id: req_id("u1"),
                upload_id: "up1".into(),
                path: s(&target),
                total_size: total,
                overwrite: false,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileUploadStarted {
                received_bytes: 0,
                resumed: false,
                restarted: false,
                ..
            }]
        ));

        // First chunk lands only in the clearly-marked .part file.
        let outs = handle_file_message(
            PanelMessage::FileUploadChunk {
                request_id: req_id("u2"),
                upload_id: "up1".into(),
                path: s(&target),
                offset: 0,
                total_size: total,
                data_b64: b64(&data[..5]),
                last: false,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileUploadProgress { received_bytes: 5, total_size: 11, complete: false, .. }]
        ));
        assert!(!target.exists(), "partial upload must not use target name");

        // Simulate machine drop: target must still not exist, part is incomplete.
        let part = part_path(&target, "up1").unwrap();
        assert_eq!(fs::metadata(&part).unwrap().len(), 5);
        let outs = handle_file_message(
            PanelMessage::FileUploadStatus {
                request_id: req_id("u3"),
                upload_id: "up1".into(),
                path: s(&target),
                total_size: total,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileUploadStatusResult { state, received_bytes: 5, .. }] if state == "incomplete"
        ));

        // Reconnect/restart: start reports honest resume offset.
        let outs = handle_file_message(
            PanelMessage::FileUploadStart {
                request_id: req_id("u4"),
                upload_id: "up1".into(),
                path: s(&target),
                total_size: total,
                overwrite: false,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileUploadStarted {
                received_bytes: 5,
                resumed: true,
                restarted: false,
                ..
            }]
        ));

        // Wrong offset is rejected with the expected offset.
        let outs = handle_file_message(
            PanelMessage::FileUploadChunk {
                request_id: req_id("u5"),
                upload_id: "up1".into(),
                path: s(&target),
                offset: 0,
                total_size: total,
                data_b64: b64(&data[..5]),
                last: false,
            },
            &mut conn,
        );
        let (code, _, _, expected) = error_of(text_msgs(outs));
        assert_eq!(code, "offset_mismatch");
        assert_eq!(expected, Some(5));

        // Finish from the resumed offset with the last chunk.
        let outs = handle_file_message(
            PanelMessage::FileUploadChunk {
                request_id: req_id("u6"),
                upload_id: "up1".into(),
                path: s(&target),
                offset: 5,
                total_size: total,
                data_b64: b64(&data[5..]),
                last: true,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileUploadDone { size: 11, .. }]
        ));
        assert_eq!(fs::read(&target).unwrap(), data);
        assert!(!part.exists(), "part file must be removed after completion");
        let outs = handle_file_message(
            PanelMessage::FileUploadStatus {
                request_id: req_id("u7"),
                upload_id: "up1".into(),
                path: s(&target),
                total_size: total,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileUploadStatusResult { state, .. }] if state == "complete"
        ));

        // Interrupted upload: last chunk shorter than total is NOT marked complete.
        let target2 = root.join("short.bin");
        handle_file_message(
            PanelMessage::FileUploadStart {
                request_id: req_id("u8"),
                upload_id: "up2".into(),
                path: s(&target2),
                total_size: 10,
                overwrite: false,
            },
            &mut conn,
        );
        let outs = handle_file_message(
            PanelMessage::FileUploadChunk {
                request_id: req_id("u9"),
                upload_id: "up2".into(),
                path: s(&target2),
                offset: 0,
                total_size: 10,
                data_b64: b64(b"1234"),
                last: true,
            },
            &mut conn,
        );
        let (code, msg, _, _) = error_of(text_msgs(outs));
        assert_eq!(code, "incomplete_upload");
        assert!(msg.contains("4 of 10"));
        assert!(!target2.exists(), "incomplete upload must not become target");
        let part2 = part_path(&target2, "up2").unwrap();
        assert_eq!(fs::metadata(&part2).unwrap().len(), 4);

        // Restart honesty: a partial larger than declared total restarts at zero.
        let target3 = root.join("restart.bin");
        fs::write(part_path(&target3, "up3").unwrap(), b"too-long-partial").unwrap();
        let outs = handle_file_message(
            PanelMessage::FileUploadStart {
                request_id: req_id("u10"),
                upload_id: "up3".into(),
                path: s(&target3),
                total_size: 4,
                overwrite: false,
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileUploadStarted {
                received_bytes: 0,
                resumed: false,
                restarted: true,
                ..
            }]
        ));

        // Abort removes partial.
        let outs = handle_file_message(
            PanelMessage::FileUploadAbort {
                request_id: req_id("u11"),
                upload_id: "up2".into(),
                path: s(&target2),
            },
            &mut conn,
        );
        assert!(matches!(
            text_msgs(outs).as_slice(),
            [NodeMessage::FileUploadAborted { aborted: true, existed: true, .. }]
        ));
        assert!(!part2.exists());

        // Overwrite guard and oversize chunk.
        let err = error_of(text_msgs(handle_file_message(
            PanelMessage::FileUploadStart {
                request_id: req_id("u12"),
                upload_id: "up4".into(),
                path: s(&target),
                total_size: 5,
                overwrite: false,
            },
            &mut conn,
        )));
        assert_eq!(err.0, "already_exists");
        handle_file_message(
            PanelMessage::FileUploadStart {
                request_id: req_id("u13"),
                upload_id: "up5".into(),
                path: s(&root.join("over.bin")),
                total_size: 3,
                overwrite: false,
            },
            &mut conn,
        );
        let err = error_of(text_msgs(handle_file_message(
            PanelMessage::FileUploadChunk {
                request_id: req_id("u14"),
                upload_id: "up5".into(),
                path: s(&root.join("over.bin")),
                offset: 0,
                total_size: 3,
                data_b64: b64(b"12345"),
                last: false,
            },
            &mut conn,
        )));
        assert_eq!(err.0, "too_large");
    }

    fn le16(b: &[u8], off: usize) -> u16 {
        u16::from_le_bytes([b[off], b[off + 1]])
    }
    fn le32(b: &[u8], off: usize) -> u32 {
        u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
    }

    /// Minimal zip reader for tests: parses central directory, checks CRC and
    /// returns `(name, bytes)` tuples.
    fn parse_zip(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
        let eocd = bytes
            .windows(4)
            .rposition(|w| w == [0x50, 0x4b, 0x05, 0x06])
            .expect("zip EOCD missing");
        let total = le16(bytes, eocd + 10) as usize;
        let cd_size = le32(bytes, eocd + 12) as usize;
        let cd_off = le32(bytes, eocd + 16) as usize;
        assert_eq!(cd_off + cd_size, eocd, "central directory bounds");
        let mut pos = cd_off;
        let mut entries = Vec::new();
        for _ in 0..total {
            assert_eq!(le32(bytes, pos), 0x0201_4b50);
            let crc = le32(bytes, pos + 16);
            let size = le32(bytes, pos + 24) as usize;
            let name_len = le16(bytes, pos + 28) as usize;
            let extra = le16(bytes, pos + 30) as usize;
            let comment = le16(bytes, pos + 32) as usize;
            let local_off = le32(bytes, pos + 42) as usize;
            let name = String::from_utf8(bytes[pos + 46..pos + 46 + name_len].to_vec()).unwrap();
            assert_eq!(le32(bytes, local_off), 0x0403_4b50);
            let local_name = le16(bytes, local_off + 26) as usize;
            let local_extra = le16(bytes, local_off + 28) as usize;
            let data_start = local_off + 30 + local_name + local_extra;
            let data = bytes[data_start..data_start + size].to_vec();
            assert_eq!(crc32_update(0, &data), crc, "crc mismatch for {name}");
            entries.push((name, data));
            pos += 46 + name_len + extra + comment;
        }
        assert_eq!(pos, eocd, "central directory fully consumed");
        entries
    }

    #[test]
    fn folder_zip_roundtrip_hash_identical_and_cleans_temp_files() {
        let root = temp_root("zip");
        let _cleanup = Cleanup(root.clone());
        let tree = root.join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::create_dir(tree.join("empty")).unwrap();
        let alpha = b"alpha contents\n".to_vec();
        let binary: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
        fs::write(tree.join("a.txt"), &alpha).unwrap();
        fs::write(tree.join("sub").join("b.bin"), &binary).unwrap();
        let mut expected_hash_a = Sha256::new();
        expected_hash_a.update(&alpha);
        let mut expected_hash_b = Sha256::new();
        expected_hash_b.update(&binary);

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", tree.join("outside-link")).unwrap();
        }
        let out_path = root.join("bundle.zip");
        let (entry_count, skipped_links) = build_zip(&tree, &out_path).unwrap();
        #[cfg(unix)]
        assert_eq!(skipped_links, 1, "symlink skipped, never followed");
        #[cfg(not(unix))]
        let _ = skipped_links;
        let zip_bytes = fs::read(&out_path).unwrap();
        let entries = parse_zip(&zip_bytes);
        assert_eq!(entries.len() as u64, entry_count);
        assert_eq!(entries.len(), 4, "a.txt, sub/, sub/b.bin, empty/");
        let get = |name: &str| {
            entries
                .iter()
                .find(|(n, _)| n == name)
                .unwrap_or_else(|| panic!("missing zip entry {name}"))
                .1
                .clone()
        };
        let got_a = get("a.txt");
        let got_b = get("sub/b.bin");
        assert_eq!(sha256_hex(&got_a), hex(&expected_hash_a.finalize()));
        assert_eq!(sha256_hex(&got_b), hex(&expected_hash_b.finalize()));
        assert_eq!(sha256_hex(&got_a), hash_file(&tree.join("a.txt")).unwrap());
        assert_eq!(sha256_hex(&got_b), hash_file(&tree.join("sub/b.bin")).unwrap());
        assert!(entries.iter().any(|(n, d)| n == "empty/" && d.is_empty()));
        assert!(!entries.iter().any(|(n, _)| n.contains("outside-link")));

        // Stream the zip through the connection protocol in bounded chunks and
        // verify the streamed bytes, then close removes the temp file.
        let mut conn = FileConnection::new(root.join("state"));
        let outs = handle_file_message(
            PanelMessage::FileZipStart {
                request_id: req_id("z1"),
                transfer_id: 7,
                path: s(&tree),
            },
            &mut conn,
        );
        let zip_size = match &text_msgs(outs)[0] {
            NodeMessage::FileZipReady {
                transfer_id: 7,
                size,
                entry_count: 4,
                ..
            } => *size,
            other => panic!("unexpected {other:?}"),
        };
        assert!(conn.zips.contains_key(&7));
        let mut streamed = Vec::new();
        let mut offset = 0u64;
        while offset < zip_size {
            let outs = handle_file_message(
                PanelMessage::FileZipRange {
                    transfer_id: 7,
                    chunk_id: 100 + offset as u32,
                    offset,
                    length: 1024,
                },
                &mut conn,
            );
            let mut bin = None;
            let mut meta = None;
            for out in outs {
                match out {
                    FileOut::Text(NodeMessage::FileRangeData {
                        transfer_id,
                        bytes,
                        eof,
                        ..
                    }) => {
                        assert_eq!(transfer_id, 100 + offset as u32);
                        meta = Some((bytes, eof));
                    }
                    FileOut::Binary(b) => bin = Some(b),
                    other => panic!("unexpected {other:?}"),
                }
            }
            let (bytes, eof) = meta.expect("range meta");
            let frame = decode_file_frame(&bin.expect("binary frame")).unwrap();
            assert_eq!(frame.transfer_id, 100 + offset as u32);
            assert_eq!(frame.payload.len(), bytes as usize);
            streamed.extend_from_slice(&frame.payload);
            offset += bytes as u64;
            if eof {
                break;
            }
        }
        assert_eq!(streamed.len() as u64, zip_size);
        assert_eq!(streamed, zip_bytes, "streamed zip bytes identical");
        handle_file_message(
            PanelMessage::FileZipClose { transfer_id: 7 },
            &mut conn,
        );
        assert!(!conn.zips.contains_key(&7));
        let zip_tmp = root.join("state").join("zip-tmp");
        let leftovers = fs::read_dir(&zip_tmp)
            .map(|rd| rd.count())
            .unwrap_or(0);
        assert_eq!(leftovers, 0, "temp zip removed on close");

        // Connection cleanup also removes mid-stream temp zips.
        handle_file_message(
            PanelMessage::FileZipStart {
                request_id: req_id("z2"),
                transfer_id: 8,
                path: s(&tree),
            },
            &mut conn,
        );
        assert!(conn.zips.contains_key(&8));
        conn.cleanup();
        assert!(conn.zips.is_empty());
        assert_eq!(fs::read_dir(&zip_tmp).map(|rd| rd.count()).unwrap_or(0), 0);
    }

    #[test]
    fn permission_denied_names_path() {
        let p = Path::new("/secret/locked/file.txt");
        let err = FileOpError::from_io(p, io::Error::from(io::ErrorKind::PermissionDenied));
        assert_eq!(err.code, "permission_denied");
        assert!(err.message.contains("/secret/locked/file.txt"));
        assert!(err.message.starts_with("permission denied"));
        assert_eq!(err.path_str(), "/secret/locked/file.txt");

        // Missing path maps to not_found and names the path.
        let err = FileOpError::from_io(p, io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(err.code, "not_found");
        assert!(err.message.contains("/secret/locked/file.txt"));

        // Non-root Unix: real chmod 000 directory gives permission_denied naming path.
        #[cfg(unix)]
        unsafe {
            use std::os::unix::fs::PermissionsExt;
            if libc::geteuid() != 0 {
                let root = temp_root("perm");
                let _cleanup = Cleanup(root.clone());
                let locked = root.join("locked");
                fs::create_dir(&locked).unwrap();
                fs::write(locked.join("file.txt"), "x").unwrap();
                fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
                let err = list_dir(&locked, 0, 10, "name", "asc", false, None).unwrap_err();
                assert_eq!(err.code, "permission_denied");
                assert!(err.message.contains("locked"));
                fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();

                // Remove permission on a file blocks read/save with the path named.
                let f = root.join("secret.txt");
                fs::write(&f, "shh").unwrap();
                fs::set_permissions(&f, fs::Permissions::from_mode(0o000)).unwrap();
                let err = read_text(&f).unwrap_err();
                assert_eq!(err.code, "permission_denied");
                assert!(err.message.contains("secret.txt"));
                fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
    }
}
