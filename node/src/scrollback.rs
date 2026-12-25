use std::collections::VecDeque;

/// Minimum scrollback kept node-side, in lines (spec: at least 10,000 lines).
pub const MIN_SCROLLBACK_LINES: usize = 10_000;
pub const DEFAULT_SCROLLBACK_LINES: usize = MIN_SCROLLBACK_LINES;
/// Upper bound for a single unterminated line, so a process that never emits a
/// newline cannot grow node memory without limit.
pub const MAX_PENDING_BYTES: usize = 1024 * 1024;

/// Line-based scrollback ring buffer. Keeps the most recent `max_lines` lines.
/// Partial (unterminated) lines are kept in `pending` and included in snapshots.
pub struct Scrollback {
    max_lines: usize,
    lines: VecDeque<String>,
    pending: String,
}

impl Scrollback {
    pub fn new(max_lines: usize) -> Self {
        let max_lines = max_lines.max(MIN_SCROLLBACK_LINES);
        Self {
            max_lines,
            lines: VecDeque::with_capacity(64),
            pending: String::new(),
        }
    }

    pub fn with_default_max() -> Self {
        Self::new(DEFAULT_SCROLLBACK_LINES)
    }

    pub fn max_lines(&self) -> usize {
        self.max_lines
    }

    /// Number of complete lines currently held.
    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.pending.is_empty()
    }

    /// Feed raw PTY output bytes. Splits on `\n`, strips a trailing `\r` per line.
    pub fn push_bytes(&mut self, data: &[u8]) {
        let text = String::from_utf8_lossy(data);
        self.pending.push_str(&text);
        while let Some(idx) = self.pending.find('\n') {
            let mut line: String = self.pending[..idx].to_string();
            if line.ends_with('\r') {
                line.pop();
            }
            self.pending.drain(..=idx);
            self.push_line(line);
        }
        self.bound_pending();
    }

    /// Split an oversized unterminated line into bounded lines.
    fn bound_pending(&mut self) {
        while self.pending.len() > MAX_PENDING_BYTES {
            let mut cut = MAX_PENDING_BYTES;
            while cut > 0 && !self.pending.is_char_boundary(cut) {
                cut -= 1;
            }
            if cut == 0 {
                break;
            }
            let line: String = self.pending.drain(..cut).collect();
            self.push_line(line);
        }
    }

    pub fn push_line(&mut self, line: String) {
        if self.lines.len() == self.max_lines {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }

    /// Snapshot of all retained lines plus any pending partial line, joined by `\n`.
    /// A trailing newline is present when the last line is complete.
    pub fn snapshot_bytes(&self) -> Vec<u8> {
        let mut out = String::new();
        for line in &self.lines {
            out.push_str(line);
            out.push('\n');
        }
        out.push_str(&self.pending);
        out.into_bytes()
    }

    pub fn snapshot(&self) -> String {
        String::from_utf8_lossy(&self.snapshot_bytes()).into_owned()
    }

    #[cfg(test)]
    pub(crate) fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cap_is_at_least_ten_thousand_lines() {
        let sb = Scrollback::with_default_max();
        assert!(sb.max_lines() >= 10_000);
        // Values below the minimum are raised to the minimum.
        assert_eq!(Scrollback::new(5).max_lines(), MIN_SCROLLBACK_LINES);
    }

    #[test]
    fn scrollback_caps_at_ten_thousand_lines_and_keeps_newest() {
        let mut sb = Scrollback::with_default_max();
        for i in 0..10_050 {
            sb.push_bytes(format!("line-{i}\n").as_bytes());
        }
        assert_eq!(sb.len(), 10_000);
        let snap = sb.snapshot();
        let lines: Vec<&str> = snap.lines().collect();
        assert_eq!(lines.len(), 10_000);
        assert_eq!(lines.first(), Some(&"line-50"));
        assert_eq!(lines.last(), Some(&"line-10049"));
    }

    #[test]
    fn scrollback_handles_chunked_partial_lines_and_crlf() {
        let mut sb = Scrollback::with_default_max();
        sb.push_bytes(b"hel");
        sb.push_bytes(b"lo\r\nwor");
        assert_eq!(sb.snapshot(), "hello\nwor");
        sb.push_bytes(b"ld\n");
        assert_eq!(sb.snapshot(), "hello\nworld\n");
    }

    #[test]
    fn unterminated_line_is_bounded() {
        let mut sb = Scrollback::with_default_max();
        let huge = vec![b'a'; MAX_PENDING_BYTES * 3 + 17];
        sb.push_bytes(&huge);
        assert!(sb.pending_len() <= MAX_PENDING_BYTES, "pending {}", sb.pending_len());
        assert_eq!(sb.len(), 3);
        // All bytes are kept, split into 3 bounded lines plus line separators.
        assert_eq!(sb.snapshot_bytes().len(), huge.len() + 3);
    }

    #[test]
    fn scrollback_ring_keeps_rolling_after_cap() {
        let mut sb = Scrollback::new(MIN_SCROLLBACK_LINES);
        for i in 0..25_000 {
            sb.push_bytes(format!("{i}\n").as_bytes());
        }
        let snap = sb.snapshot();
        assert_eq!(snap.lines().count(), 10_000);
        assert_eq!(snap.lines().next(), Some("15000"));
        assert_eq!(snap.lines().last(), Some("24999"));
    }
}
