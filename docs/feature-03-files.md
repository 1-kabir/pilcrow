# Feature 3 — Files backend / protocol / tests

Scope: node file operations, panel relay + HTTP API and tests. No panel Files UI
(layout is held for Kabir's UI pass).

Spec source: Hindsight `kabir-build` document `pilcrow-03-files` (recalled this
session; matches the feature spec pasted by Kabir) plus the feature brief.
Branch `feat/files`, stacked on `feat/terminal` at
`1e1c7e59fa8112893d62eec45470a9318730fb85`.

## Node side (`node/src/files.rs`, protocol in `node/src/protocol.rs`)

- **Path guard** (`guard_path`): every operation accepts absolute paths only,
  rejects NUL bytes and any `..` component (`path_traversal`). Relative paths
  return `invalid_path`. Copy/move refuse a destination inside the source tree
  (`invalid_destination`).
- **Access model**: plain `std::fs` as the node user. No elevation, no per-OS
  privilege path. Permission errors map to `permission_denied` with a message
  that names the path, e.g. `permission denied: /root/locked (Permission denied ...)`.
- **Listing**: `file_list` supports `offset`, `limit` (default 100, max 1000),
  `sort` (`name`, `size`, `mtime`, `type`), `order` (`asc`/`desc`), `hidden`
  (default false, dot-prefix hidden), and `search` (case-insensitive name
  substring). Entries carry name, path, size, mtime_ms, kind
  (`file`/`dir`/`symlink`/`other`), hidden, is_symlink. Scan is capped at 50,000
  entries (`has_more`/`truncated`) so memory stays bounded.
- **CRUD**: `file_create` (file/folder, fails if exists), `file_rename`
  (same folder, rejects separators), `file_move`, `file_copy`
  (streaming 64 KiB buffer; recursive flag required for folders; symlinks are
  copied as links, never followed), `file_delete`.
- **Delete**: permanent delete for now (trash is the later call per spec open
  question). `file_delete` first returns `file_delete_preview` with `item_count`
  and `symlink_count` (`requires_confirm: true`) and deletes nothing; the panel
  must send `confirm: true` to delete. Folders require `recursive: true`
  (`is_directory` otherwise). Recursive walk uses `symlink_metadata` and never
  descends into symlinks: symlinks are unlinked as links. `follow_symlinks` is
  an explicit warning flag; even when set, outside links are not followed and
  are reported in `symlinks_not_followed`.
- **Text read / atomic save**: `file_read` returns content + `mtime_ms` +
  SHA-256 `hash` + size; UTF-8 only (`not_text`), max 2 MiB (`too_large`).
  `file_save` requires the conflict token; a mismatch (mtime or hash, missing
  token over an existing file, or file removed since read) returns `conflict`
  and leaves the file untouched. `force: true` overwrites explicitly.
  Write is atomic: temp file in the same folder (`.name.pilcrow-save-*.tmp`),
  `sync_all`, keep permissions, rename over target; temp is removed on error.
- **Chunked upload**: `file_upload_start/chunk/abort/status`. Chunk size 8 MiB
  (`FILE_CHUNK_SIZE`), no hard upload cap. Partial data is always a sibling
  `.<upload_id>.part` file, never the target name. `start` reports honest
  `received_bytes`/`resumed`/`restarted`; `chunk` enforces `offset` equals the
  current partial length (`offset_mismatch` with `expected_offset`); `last`
  with fewer bytes than `total_size` returns `incomplete_upload` and keeps the
  `.part` file; complete uploads fsync and rename into place, then remove the
  part. A machine drop leaves the `.part` file clearly incomplete; status says
  `incomplete` with the exact byte count.
- **Range read / download**: `file_read_range` opens the file, seeks to
  `offset`, reads at most `MAX_RANGE_CHUNK` (256 KiB), returns
  `file_range_data { offset, bytes, eof }` plus a binary frame. Chunk size is
  bounded regardless of requested length; files are never loaded whole.
- **Folder zip**: `file_zip_start` writes a store-method zip of the folder to a
  temp file under `<state_dir>/zip-tmp` in 64 KiB streaming chunks (symlinks
  skipped, never followed, cap 60,000 entries), returns `file_zip_ready` with
  size; `file_zip_range` streams chunks; `file_zip_close` deletes the temp file.
  Temp zips are also deleted on node connection end and at node startup.
- **Protocol messages** (`file_*` JSON on the existing `/node/ws` socket, with
  `request_id` correlation). File data uses binary frames with 9-byte header
  `[kind u8 = 0x10][transfer_id u32 BE][seq u32 BE]` + payload. File errors are
  `file_error { request_id?, transfer_id?, path?, code, message, expected_offset? }`.

### Process hygiene

- Node file code spawns no processes and no long-lived streams. Every open file
  is dropped at the end of the operation.
- Memory per operation is bounded: 64 KiB copy/hash buffers, 256 KiB range
  chunks, 8 MiB upload chunk cap, bounded listing scan, bounded zip entry count.
- Temp files: save temps removed on error/rename; zip temps removed on close,
  on connection drop (`FileConnection::cleanup`) and on node startup
  (`cleanup_zip_tmp`); upload `.part` files are intentional incomplete state and
  removed on completion or abort.
- Panel HTTP streaming pulls one 256 KiB chunk at a time and stops on response
  close; panel `FileHub` rejects pending requests/transfers on node disconnect
  and on panel close.

## Panel side (`panel/src/files.js`, routes in `panel/src/server.js`)

All routes require the panel session cookie and a known `machine_id`; offline
machine returns HTTP 503 `machine_offline`. File errors map to HTTP status:
`not_found` 404, `permission_denied` 403, `conflict`/`already_exists`/
`offset_mismatch`/`incomplete_upload` 409, `path_traversal`/`invalid_path`/
`invalid_destination`/`is_directory`/`not_directory` 400, `too_large` 413,
`not_text` 415, `range_not_satisfiable` 416, `timeout` 504. Responses include
`code`, `message`, `path`, `expected_offset` where present.

Routes:

- `GET /api/files/list` (`machine_id`, `path`, `offset`, `limit`, `sort`, `order`,
  `hidden`, `search`)
- `GET /api/files/stat`, `GET /api/files/read` (`machine_id`, `path`)
- `POST /api/files/save` (`machine_id`, `path`, `content`, `expected_mtime_ms?`,
  `expected_hash?`, `force?`)
- `POST /api/files/create` (`machine_id`, `path`, `kind`)
- `POST /api/files/rename` (`machine_id`, `path`, `new_name`)
- `POST /api/files/move`, `POST /api/files/copy` (`machine_id`, `src`, `dest`,
  `recursive?`)
- `POST /api/files/delete` (`machine_id`, `path`, `recursive?`, `confirm?`,
  `follow_symlinks?`) — returns preview count without `confirm`, deletes with it
- `POST /api/files/upload/start` (`machine_id`, `path`, `total_size`,
  `upload_id?`, `overwrite?`) — returns `upload_id`, `received_bytes`,
  `resumed`, `restarted`, `chunk_size` (8 MiB)
- `POST /api/files/upload/chunk?machine_id=&upload_id=&path=&offset=&total_size=&last=`
  with raw `application/octet-stream` body (max 8 MiB)
- `POST /api/files/upload/abort`, `GET /api/files/upload/status`
- `GET /api/files/download?machine_id=&path=` — streams with HTTP Range
  (`bytes=start-end`, `bytes=start-`, `bytes=-suffix`), answers 206 with
  `Content-Range`, 416 with `Content-Range: bytes */size` when unsatisfiable,
  200 for full file; `Accept-Ranges: bytes`. Content types are guessed for
  media/text; script-capable types (`.html`, `.htm`, `.xhtml`, `.svg`, `.js`,
  `.mjs`, `.css`, `.xml`, …) are served as `application/octet-stream` with
  `Content-Disposition: attachment` and `X-Content-Type-Options: nosniff`, so
  preview cannot execute files in the panel origin.
- `GET /api/files/zip?machine_id=&path=` — streams the folder zip as
  `application/zip` attachment, pulls chunks through the relay, then sends
  `file_zip_close` in `finally`.

## Tests

- `node` (`cargo test --no-fail-fast`): 53 tests (42 previous + 10 new file
  engine tests + 1 new protocol test). File tests cover CRUD, pagination/hidden/
  sort/search, path traversal guard on operations and destination-inside-source,
  atomic save + conflict detection + temp cleanup, range read chunks/eof,
  recursive delete preview/confirm count, Unix symlink delete guard, chunked
  upload resume/restart/interrupted honesty/abort/limits, folder zip hash-
  identical round trip + streamed ranges + temp cleanup, and permission-denied
  path naming (including a real chmod 000 check because the test user was not
  root).
- `panel` (`npm test`): 19 tests (15 previous + 4 new file relay/API tests):
  HTTP API auth/machine checks/CRUD relay/error mapping (403 permission denied
  with path, 409 conflict, 400 traversal), HTTP Range end to end through the
  relay with 206/416/multi-chunk pulls and unsafe-type handling, chunked upload
  relay with progress, offset mismatch, machine drop mid-upload and resume
  honesty, and folder zip streaming with transfer close.

## Unproven / gaps

- **Windows is unproven**: Windows paths/drive letters, Windows permission
  errors, Windows rename-over-existing during atomic save/upload completion,
  and Windows locking are not tested here (Linux only). The code uses `std::fs`
  and `cfg(windows)` fallbacks, but no Windows run was done.
- Panel tests use a scripted node socket (as feature 2 did); the real compiled
  node binary talking to a running panel end to end was not run. Node and panel
  protocol logic are tested separately.
- Node file operations run on the node connection task; memory is bounded, but a
  very large folder zip/copy/delete can take long enough to delay other node
  messages and heartbeats until it finishes. Not tested at huge-folder scale.
- Trash/recycle-bin delete is not implemented (permanent delete + preview count
  + confirm for now, per spec open question default).
- Editor UI (CodeMirror/Monaco), markdown rendering, syntax highlighting,
  line numbers, find/replace, theme/font, list/grid view are UI scope and not
  built. Only the protocol/backend support (read, atomic save, conflict token,
  preview content types, range streaming) exists.
- 500 MB video seek ≤3s acceptance and the 100 MB upload acceptance were not run
  at that scale here; range/upload mechanics are unit-tested with smaller data.
- No file sync, version history, collaborative editing, archive extraction, or
  full-text search (out of scope).
