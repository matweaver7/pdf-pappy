//! Debug tracing: timestamped log lines and timing spans.
//!
//! Compiled in only for debug builds (`cargo build` / `cargo run`) or when the
//! `trace` feature is on (`cargo run --release --features trace`, for timings
//! that aren't skewed by an unoptimised build). In a plain release build every
//! `trace!` and `span!` expands to nothing and this module has no code.
//!
//! Output goes to `$PAPPY_LOG`, or `/tmp/pappy-debug.log` when unset:
//!
//!     tail -f /tmp/pappy-debug.log
//!
//! Each line: milliseconds since start, thread, message.

/// Log a line (format! syntax). No-op in release builds.
#[macro_export]
macro_rules! trace {
    ($($arg:tt)*) => {{
        #[cfg(any(debug_assertions, feature = "trace"))]
        $crate::debug::write(format_args!($($arg)*));
        // Keep the arguments "used" so release builds don't warn.
        #[cfg(not(any(debug_assertions, feature = "trace")))]
        if false { let _ = format_args!($($arg)*); }
    }};
}

/// Time the rest of the enclosing scope; logs `name [detail] 12.3ms` on drop.
/// `let _s = span!("present");` or `span!("render", "page {}", p)`.
/// Bind it to a named variable (`_s`, not `_`), or it drops immediately.
#[macro_export]
macro_rules! span {
    ($name:expr) => {
        $crate::debug::Span::new($name, String::new())
    };
    ($name:expr, $($arg:tt)*) => {
        $crate::debug::Span::new($name, {
            #[cfg(any(debug_assertions, feature = "trace"))]
            { format!($($arg)*) }
            #[cfg(not(any(debug_assertions, feature = "trace")))]
            { if false { let _ = format_args!($($arg)*); } }
        })
    };
}

#[cfg(any(debug_assertions, feature = "trace"))]
mod imp {
    use std::fs::File;
    use std::io::Write;
    use std::sync::{Mutex, OnceLock};
    use std::time::Instant;

    struct Log {
        start: Instant,
        file: Option<Mutex<File>>,
    }

    fn log() -> &'static Log {
        static LOG: OnceLock<Log> = OnceLock::new();
        LOG.get_or_init(|| {
            let path =
                std::env::var_os("PAPPY_LOG").unwrap_or_else(|| "/tmp/pappy-debug.log".into());
            // Truncate: one log per run keeps the numbers easy to read.
            let file = File::create(path).ok().map(Mutex::new);
            Log {
                start: Instant::now(),
                file,
            }
        })
    }

    /// Start the clock and open the log (otherwise it starts on first use).
    pub fn init() {
        let _ = log();
        write(format_args!("--- pappy debug log ---"));
    }

    pub fn write(msg: std::fmt::Arguments) {
        let l = log();
        let Some(f) = &l.file else { return };
        let ms = l.start.elapsed().as_secs_f64() * 1000.0;
        let t = std::thread::current();
        let name = t.name().unwrap_or("?");
        // One write per line, unbuffered: survives a forced `_exit`.
        let line = format!("{ms:>10.1} {name:<8} {msg}\n");
        if let Ok(mut f) = f.lock() {
            let _ = f.write_all(line.as_bytes());
        }
    }

    pub struct Span {
        name: &'static str,
        detail: String,
        start: Instant,
    }

    impl Span {
        pub fn new(name: &'static str, detail: String) -> Span {
            Span {
                name,
                detail,
                start: Instant::now(),
            }
        }
    }

    impl Drop for Span {
        fn drop(&mut self) {
            let ms = self.start.elapsed().as_secs_f64() * 1000.0;
            if self.detail.is_empty() {
                write(format_args!("{} {ms:.1}ms", self.name));
            } else {
                write(format_args!("{} [{}] {ms:.1}ms", self.name, self.detail));
            }
        }
    }

    static KEY_AT: Mutex<Option<(String, Instant)>> = Mutex::new(None);

    /// Note a keypress, so the next painted frame can report key→paint latency.
    pub fn key_pressed(key: &dyn std::fmt::Debug) {
        write(format_args!("key {key:?}"));
        if let Ok(mut k) = KEY_AT.lock() {
            *k = Some((format!("{key:?}"), Instant::now()));
        }
    }

    /// A frame reached the terminal: log how long since the last key.
    pub fn frame_painted() {
        if let Ok(mut k) = KEY_AT.lock()
            && let Some((key, t)) = k.take()
        {
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            write(format_args!("LATENCY key {key} -> paint {ms:.1}ms"));
        }
    }
}

#[cfg(not(any(debug_assertions, feature = "trace")))]
mod imp {
    pub fn init() {}

    pub struct Span;

    impl Span {
        #[inline(always)]
        pub fn new<T>(_name: &'static str, _detail: T) -> Span {
            Span
        }
    }

    #[inline(always)]
    pub fn key_pressed<T: ?Sized>(_key: &T) {}
    #[inline(always)]
    pub fn frame_painted() {}
}

pub use imp::*;
