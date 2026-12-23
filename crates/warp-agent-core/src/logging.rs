//! File logging: devtools-style readable lines into a daily-rolling file under
//! the suite's shared ~/.warp/logs. Best effort — an unwritable home keeps
//! stderr logging.

use crate::paths::AppPaths;

pub fn initialize() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    warpui_kit_platform::logging::init(&AppPaths::logs_dir(), "warpagent-")
}

/// The shared crash line: payload and a captured backtrace at error level,
/// plus the terminal line the GUI's crash net always printed.
pub fn log_panic(info: &std::panic::PanicHookInfo<'_>) {
    let message = info.to_string();
    let backtrace = std::backtrace::Backtrace::force_capture();
    tracing::error!("panic: {message}\n{backtrace}");
    eprintln!("[warp-agent] panic: {message}");
}

/// Install the crash net for the headless host. A detached `serve` has null
/// stderr, so a panic is only diagnosable once it reaches the shared log.
pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(log_panic));
}
