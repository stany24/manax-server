//! The server's log: the console, and the shared log files in the data directory (`logs/`), the last days of the
//! owner's limits kept. Panics are logged there too.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::io;
use std::panic::PanicHookInfo;

use manax_library::dto::bounds::Bounded;
use manax_library::dto::limits::ServerLimitsDto;
use manax_library::logging::log_files;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::config::Config;

/// Sets the process-wide log and the panic hook. Fails if a log is already set or the log folder cannot be created.
pub fn init(config: &Config) -> io::Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,tower_http=info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .with(log_files(config.logs_dir(), retained_days(config))?)
        .try_init()
        .map_err(io::Error::other)?;
    std::panic::set_hook(Box::new(log_panic));
    Ok(())
}

// Read apart from the limits of the state: the log is set before them, so that loading them can report a bad file.
fn retained_days(config: &Config) -> usize {
    let limits = std::fs::read(config.data_dir.join("limits.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<ServerLimitsDto>(&bytes).ok())
        .filter(|limits| limits.validate().is_ok())
        .unwrap_or_default();
    limits.log_retention_days as usize
}

// Instead of the default hook, which writes to stderr only. A panic in a request or a spawned task ends that task
// alone, so the server keeps running and this line is all that is left of it.
fn log_panic(info: &PanicHookInfo<'_>) {
    let thread = std::thread::current();
    let thread = thread.name().unwrap_or("unnamed");
    let message = info.payload_as_str().unwrap_or("(no message)");
    let location = info.location().map(ToString::to_string).unwrap_or_default();
    let backtrace = Backtrace::capture();
    if backtrace.status() == BacktraceStatus::Captured {
        tracing::error!(thread, %location, "panicked: {message}\n{backtrace}");
    } else {
        tracing::error!(thread, %location, "panicked: {message}");
    }
}

/// Text the client chose, without its control characters: a line break in a log line could forge the next one.
pub fn sanitize(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_drops_line_breaks_and_escapes() {
        assert_eq!(
            sanitize("bob\n2026-12-09 INFO admin\r\x1b[31m"),
            "bob2026-12-09 INFO admin[31m"
        );
        assert_eq!(sanitize("Élodie 東京"), "Élodie 東京");
    }
}
