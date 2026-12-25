use anyhow::{bail, Result};
use std::sync::atomic::{AtomicU8, Ordering};

pub const ERROR: u8 = 0;
pub const WARN: u8 = 1;
pub const INFO: u8 = 2;
pub const DEBUG: u8 = 3;

static LEVEL: AtomicU8 = AtomicU8::new(INFO);

pub fn init_from_env() -> Result<()> {
    let raw = std::env::var("PILCROW_LOG_LEVEL").ok();
    let value = match raw.as_deref().map(str::trim) {
        None | Some("") => INFO,
        Some(text) => match text.to_ascii_lowercase().as_str() {
            "error" => ERROR,
            "warn" => WARN,
            "info" => INFO,
            "debug" => DEBUG,
            other => bail!(
                "invalid PILCROW_LOG_LEVEL \"{other}\": expected one of error, warn, info, debug"
            ),
        },
    };
    LEVEL.store(value, Ordering::Relaxed);
    Ok(())
}

pub fn level() -> u8 {
    LEVEL.load(Ordering::Relaxed)
}

pub fn enabled(level: u8) -> bool {
    level <= LEVEL.load(Ordering::Relaxed)
}

pub fn log(level: u8, message: String) {
    if enabled(level) {
        eprintln!("{message}");
    }
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        $crate::logging::log($crate::logging::ERROR, format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        $crate::logging::log($crate::logging::WARN, format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        $crate::logging::log($crate::logging::INFO, format!($($arg)*))
    };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        $crate::logging::log($crate::logging::DEBUG, format!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_filter_messages() {
        assert!(ERROR <= INFO);
        assert!(INFO <= INFO);
        assert!(DEBUG > INFO);
        assert!(enabled(ERROR));
    }
}
