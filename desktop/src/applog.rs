//! Plain-text app log in `%LOCALAPPDATA%\TapFeed\logs\app.log`, passwords removed.

use std::io::Write;
use std::sync::Mutex;

static LOCK: Mutex<()> = Mutex::new(());
const MAX_BYTES: u64 = 2 * 1024 * 1024;

pub fn write(line: &str) {
    // Tests exercise failure paths; their lines must not land in the real log.
    if cfg!(test) {
        return;
    }
    let _g = LOCK.lock();
    // Worked out once: every line used to re-create the folders first.
    static PATH: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let path = PATH.get_or_init(|| crate::runtime::logs_dir().join("app.log"));
    if path.metadata().map(|m| m.len() > MAX_BYTES).unwrap_or(false) {
        let _ = std::fs::rename(path, path.with_extension("old.log"));
    }
    let open = || std::fs::OpenOptions::new().create(true).append(true).open(path);
    // The folder was deleted while the app ran: make it again.
    let file = open().or_else(|_| {
        crate::runtime::logs_dir();
        open()
    });
    if let Ok(mut f) = file {
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
        let _ = writeln!(f, "{now}  {}", crate::mpv::redact(line));
    }
}
