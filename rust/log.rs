//! Logging compatible with src/log.c: console (ERROR -> stderr, INFO/DEBUG -> stdout,
//! `[YYYY-MM-DD HH:MM:SS] LEVEL: msg` local time) or, when syslog is enabled, syslog INSTEAD
//! of console. DEBUG is dropped unless debug is on. `Notice` is console INFO / syslog NOTICE.
use std::ffi::CString;
use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Error,
    Notice,
    Info,
    Debug,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Route {
    Drop,
    Console(Stream, &'static str),
    Syslog(libc::c_int),
}

fn route(level: Level, debug: bool, syslog: bool) -> Route {
    if level == Level::Debug && !debug {
        return Route::Drop;
    }
    if syslog {
        return Route::Syslog(match level {
            Level::Error => libc::LOG_ERR,
            Level::Notice => libc::LOG_NOTICE,
            Level::Info => libc::LOG_INFO,
            Level::Debug => libc::LOG_DEBUG,
        });
    }
    match level {
        Level::Error => Route::Console(Stream::Stderr, "ERROR"),
        Level::Debug => Route::Console(Stream::Stdout, "DEBUG"),
        Level::Notice | Level::Info => Route::Console(Stream::Stdout, "INFO"),
    }
}

fn format_line(tm: &libc::tm, label: &str, msg: &str) -> String {
    format!(
        "[{:04}-{:02}-{:02} {:02}:{:02}:{:02}] {label}: {msg}\n",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn local_now() -> libc::tm {
    // SAFETY: zeroed tm is valid; localtime_r fills it from a valid time_t.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    }
}

pub struct Logger {
    syslog: bool,
    debug: bool,
}

impl Logger {
    pub fn new(syslog: bool, debug: bool) -> Self {
        if syslog {
            // ident must outlive the process-wide syslog state
            let ident = Box::leak(CString::new("sdh-proxy").unwrap().into_boxed_c_str());
            unsafe { libc::openlog(ident.as_ptr(), libc::LOG_PID, libc::LOG_DAEMON) };
        }
        Logger { syslog, debug }
    }

    pub fn log(&mut self, level: Level, msg: &str) {
        match route(level, self.debug, self.syslog) {
            Route::Drop => {}
            Route::Syslog(prio) => {
                if let Ok(c) = CString::new(msg.replace('\0', " ")) {
                    unsafe { libc::syslog(prio, c"%s".as_ptr(), c.as_ptr()) };
                }
            }
            Route::Console(stream, label) => {
                let line = format_line(&local_now(), label, msg);
                // write errors (closed pipe) are ignored like fprintf in the C version
                let _ = match stream {
                    Stream::Stdout => std::io::stdout().lock().write_all(line.as_bytes()),
                    Stream::Stderr => std::io::stderr().lock().write_all(line.as_bytes()),
                };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_suppressed_unless_enabled() {
        for syslog in [false, true] {
            assert_eq!(route(Level::Debug, false, syslog), Route::Drop);
        }
        assert_eq!(
            route(Level::Debug, true, false),
            Route::Console(Stream::Stdout, "DEBUG")
        );
        assert_eq!(
            route(Level::Debug, true, true),
            Route::Syslog(libc::LOG_DEBUG)
        );
    }

    #[test]
    fn console_streams_and_labels() {
        assert_eq!(
            route(Level::Error, false, false),
            Route::Console(Stream::Stderr, "ERROR")
        );
        assert_eq!(
            route(Level::Info, false, false),
            Route::Console(Stream::Stdout, "INFO")
        );
        assert_eq!(
            route(Level::Notice, false, false),
            Route::Console(Stream::Stdout, "INFO")
        );
    }

    #[test]
    fn syslog_replaces_console() {
        assert_eq!(
            route(Level::Error, false, true),
            Route::Syslog(libc::LOG_ERR)
        );
        assert_eq!(
            route(Level::Info, false, true),
            Route::Syslog(libc::LOG_INFO)
        );
        assert_eq!(
            route(Level::Notice, false, true),
            Route::Syslog(libc::LOG_NOTICE)
        );
    }

    #[test]
    fn line_format_matches_c() {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = 126;
        tm.tm_mon = 0;
        tm.tm_mday = 5;
        tm.tm_hour = 3;
        tm.tm_min = 4;
        tm.tm_sec = 9;
        assert_eq!(
            format_line(&tm, "ERROR", "boom"),
            "[2026-01-05 03:04:09] ERROR: boom\n"
        );
    }

    #[test]
    fn local_now_is_sane() {
        let tm = local_now();
        assert!(
            tm.tm_year >= 125 && (0..12).contains(&tm.tm_mon) && (1..=31).contains(&tm.tm_mday)
        );
    }
}
