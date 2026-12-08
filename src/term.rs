//! Terminal setup/teardown, geometry detection, and screen primitives.

use crate::view::Geometry;
use crossterm::{QueueableCommand, cursor, event, style, terminal};
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Protocol-specific bytes `restore` sends to free terminal-side images.
static TEARDOWN: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

/// Register bytes to send on every restore (exit, panic, suspend).
pub fn set_teardown(bytes: Vec<u8>) {
    let _ = TEARDOWN.set(bytes);
}

thread_local! {
    static QUIET_PANIC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f`, turning a panic into `Err(message)` without restoring the
/// terminal or printing over the screen (the panic hook stays quiet).
pub fn catch_quietly<T>(f: impl FnOnce() -> T) -> Result<T, String> {
    QUIET_PANIC.with(|q| q.set(true));
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    QUIET_PANIC.with(|q| q.set(false));
    r.map_err(|e| {
        e.downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| e.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".into())
    })
}

/// Puts the terminal into viewer mode; restores it on drop, on panic, and via
/// `restore()` from any exit path.
pub struct Guard;

impl Guard {
    pub fn enter() -> io::Result<Guard> {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if QUIET_PANIC.with(|q| q.get()) {
                // Caught by `catch_quietly`: keep the terminal as it is.
                crate::trace!("isolated panic: {info}");
                return;
            }
            restore();
            prev(info);
        }));
        enter_mode()?;
        Ok(Guard)
    }
}

fn enter_mode() -> io::Result<()> {
    terminal::enable_raw_mode()?;
    keep_ctrl_c_signal();
    ACTIVE.store(true, Ordering::SeqCst);
    let mut out = io::stdout();
    out.queue(terminal::EnterAlternateScreen)?
        .queue(cursor::Hide)?
        .queue(terminal::DisableLineWrap)?
        .queue(event::EnableFocusChange)?
        .queue(terminal::Clear(terminal::ClearType::All))?;
    out.flush()
}

/// Raw mode turns Ctrl-C into an ordinary key, which only reaches us when the
/// main loop gets round to reading it. Turn signal generation back on, so the
/// kernel sends SIGINT to us *and* our `pdftoppm` children however busy we
/// are, but disable every signal character except Ctrl-C (VINTR): Ctrl-Z and
/// Ctrl-\ stay plain keys, and macOS's Ctrl-T status line can't print over the
/// page. `disable_raw_mode` restores the saved termios, undoing all of this.
fn keep_ctrl_c_signal() {
    use std::os::fd::AsRawFd;
    let Ok(tty) = std::fs::File::open("/dev/tty") else {
        return; // Ctrl-C still works as a key (see App::on_event)
    };
    let fd = tty.as_raw_fd();
    // SAFETY: plain termios calls on a valid fd with a zero-initialised struct.
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) != 0 {
            return;
        }
        t.c_lflag |= libc::ISIG;
        t.c_cc[libc::VQUIT] = libc::_POSIX_VDISABLE;
        t.c_cc[libc::VSUSP] = libc::_POSIX_VDISABLE;
        #[cfg(any(
            target_os = "macos",
            target_os = "freebsd",
            target_os = "openbsd",
            target_os = "netbsd",
            target_os = "dragonfly"
        ))]
        {
            t.c_cc[libc::VDSUSP] = libc::_POSIX_VDISABLE;
            t.c_cc[libc::VSTATUS] = libc::_POSIX_VDISABLE;
        }
        libc::tcsetattr(fd, libc::TCSANOW, &t);
    }
}

/// How long the main loop gets to notice `quit` and exit cleanly after
/// SIGINT/SIGTERM/SIGHUP before the signal thread forces the exit.
const QUIT_GRACE: Duration = Duration::from_millis(300);
/// Upper bound on the forced exit's terminal restore (the terminal may not be
/// reading).
const RESTORE_TIMEOUT: Duration = Duration::from_millis(500);

/// Quit on SIGINT (Ctrl-C), SIGTERM or SIGHUP, no matter what the main thread
/// is doing. The first signal sets `quit` for a clean exit; if we're still
/// running `QUIT_GRACE` later, or on a second signal, the terminal is restored
/// from this thread, `cleanup` runs, and the process exits with status 130.
pub fn quit_on_signals(
    quit: Arc<AtomicBool>,
    cleanup: impl Fn() + Send + Sync + 'static,
) -> io::Result<()> {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let mut signals = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP])?;
    let cleanup: Arc<dyn Fn() + Send + Sync> = Arc::new(cleanup);
    std::thread::spawn(move || {
        for _ in signals.forever() {
            if quit.swap(true, Ordering::SeqCst) {
                force_exit(&*cleanup);
            }
            let cleanup = cleanup.clone();
            std::thread::spawn(move || {
                std::thread::sleep(QUIT_GRACE);
                force_exit(&*cleanup);
            });
        }
    });
    Ok(())
}

fn force_exit(cleanup: &dyn Fn()) -> ! {
    crate::trace!("forced exit");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        emergency_restore();
        let _ = tx.send(());
    });
    let _ = rx.recv_timeout(RESTORE_TIMEOUT);
    cleanup();
    crate::trace!("forced exit: restored, exiting");
    // Not `process::exit`: that flushes stdout first, which needs the stdout
    // lock the stuck main thread is holding, and would hang right here.
    // SAFETY: `_exit` just ends the process.
    unsafe { libc::_exit(130) }
}

/// Restore for a forced exit. Writes straight to fd 1 rather than through
/// `io::stdout()`, whose lock the main thread may be holding, stuck mid-write.
fn emergency_restore() {
    use std::os::fd::FromRawFd;
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    // ST first, to end any escape sequence (or tmux passthrough) the main
    // thread left half-written; then free images, clear, and undo
    // `enter_mode`: focus events, line wrap, alternate screen, cursor.
    let mut bytes = b"\x1b\\".to_vec();
    if let Some(t) = TEARDOWN.get() {
        bytes.extend_from_slice(t);
    }
    bytes.extend_from_slice(b"\x1b[2J\x1b[?1004l\x1b[?7h\x1b[?1049l\x1b[?25h");
    // SAFETY: fd 1 stays open for the life of the process; ManuallyDrop
    // keeps the File from closing it.
    let mut out = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(1) });
    let _ = out.write_all(&bytes);
    let _ = terminal::disable_raw_mode();
}

/// Ctrl-Z: restore the terminal, stop ourselves with SIGTSTP, and re-enter
/// viewer mode once the shell resumes us (`fg`).
pub fn suspend() -> io::Result<()> {
    restore();
    let _ = signal_hook::low_level::raise(signal_hook::consts::SIGTSTP);
    // Execution continues here after SIGCONT.
    enter_mode()
}

impl Drop for Guard {
    fn drop(&mut self) {
        restore();
    }
}

/// Idempotent terminal restore. Clears the screen first so no inline image
/// survives in the cells after we leave, then frees any terminal-side images.
pub fn restore() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = io::stdout();
    if let Ok((cols, rows)) = terminal::size() {
        let _ = clear_rows(&mut out, cols, rows);
    }
    if let Some(t) = TEARDOWN.get() {
        let _ = out.write_all(t);
    }
    let _ = out
        .queue(terminal::Clear(terminal::ClearType::All))
        .and_then(|o| o.queue(event::DisableFocusChange))
        .and_then(|o| o.queue(terminal::EnableLineWrap))
        .and_then(|o| o.queue(terminal::LeaveAlternateScreen))
        .and_then(|o| o.queue(cursor::Show));
    let _ = out.flush();
    let _ = terminal::disable_raw_mode();
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CellOverride {
    pub cell: Option<(f64, f64)>,
    pub hidpi: Option<f64>,
    /// The terminal reports its size in points, not pixels (iTerm2), so a
    /// small cell means Retina.
    pub reports_points: bool,
}

/// Pane size and cell size in device pixels. Never blocks: uses
/// `TIOCGWINSZ` (via crossterm) and falls back to a 1:2 cell.
pub fn geometry(ov: CellOverride, status_bar: bool) -> io::Result<Geometry> {
    let ws = terminal::window_size()?;
    let (cols, rows) = (ws.columns.max(1), ws.rows.max(1));
    let (cw, ch, from_cli) = match ov.cell {
        Some((w, h)) => (w, h, true),
        None if ws.width > 0 && ws.height > 0 => (
            ws.width as f64 / cols as f64,
            ws.height as f64 / rows as f64,
            false,
        ),
        None => (8.0, 16.0, false),
    };
    let scale = match ov.hidpi {
        Some(s) => s,
        // Points rather than pixels (or the fallback): assume Retina.
        None if !from_cli && (ov.reports_points || ws.width == 0) && cw < 12.0 => 2.0,
        None => 1.0,
    };
    Ok(Geometry {
        cols,
        rows,
        cell_w: cw * scale,
        cell_h: ch * scale,
        status_rows: u16::from(status_bar && rows > 1),
    })
}

static BLANK_TOGGLE: AtomicBool = AtomicBool::new(false);

/// Wipe inline images from rows `0..rows` by overwriting every cell.
///
/// tmux drops writes that don't change its grid, and `EL`/`ED` on an
/// already-empty line are no-ops, so plain spaces over blank cells would never
/// reach iTerm2 and the image would ghost. We alternate between a space and
/// U+2800 BRAILLE PATTERN BLANK (visually identical): every clear changes the
/// grid, so tmux really repaints those cells and iTerm2 drops the image.
pub fn clear_rows(out: &mut impl Write, cols: u16, rows: u16) -> io::Result<()> {
    let braille = !BLANK_TOGGLE.fetch_xor(true, Ordering::Relaxed);
    let blank = if braille { "\u{2800}" } else { " " }.repeat(cols as usize);
    for row in 0..rows {
        out.queue(cursor::MoveTo(0, row))?;
        out.write_all(blank.as_bytes())?;
    }
    Ok(())
}

pub fn clear_image_area(out: &mut impl Write, g: Geometry) -> io::Result<()> {
    clear_rows(out, g.cols, g.image_rows())
}

/// Full-pane help overlay. The caller must have cleared the image first.
pub fn draw_help(out: &mut impl Write, g: Geometry, lines: &[(&str, &str)]) -> io::Result<()> {
    let key_w = lines
        .iter()
        .map(|(k, _)| k.chars().count())
        .max()
        .unwrap_or(0);
    let mut rows: Vec<String> = vec![" pappy — keys".into(), String::new()];
    rows.extend(lines.iter().map(|(k, d)| format!("   {k:<key_w$}   {d}")));
    rows.push(String::new());
    rows.push(" press any key to return".into());
    for (i, row) in rows.iter().take(g.rows as usize).enumerate() {
        let text: String = row.chars().take(g.cols as usize).collect();
        out.queue(cursor::MoveTo(0, i as u16))?;
        out.queue(style::Print(text))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineStyle {
    Normal,
    Selected,
    Dim,
}

/// Outline overlay in the image area: a header row, then `lines` (already
/// padded to the pane width). Remaining rows are blanked.
pub fn draw_outline(
    out: &mut impl Write,
    g: Geometry,
    header: &str,
    lines: &[(String, LineStyle)],
) -> io::Result<()> {
    let width = g.cols as usize;
    let pad = |s: &str| -> String {
        let mut t: String = s.chars().take(width).collect();
        let n = t.chars().count();
        t.push_str(&" ".repeat(width - n));
        t
    };
    out.queue(cursor::MoveTo(0, 0))?
        .queue(style::SetAttribute(style::Attribute::Bold))?
        .queue(style::Print(pad(header)))?
        .queue(style::SetAttribute(style::Attribute::Reset))?;
    for row in 1..g.image_rows() {
        out.queue(cursor::MoveTo(0, row))?;
        match lines.get(row as usize - 1) {
            Some((text, st)) => {
                let attr = match st {
                    LineStyle::Normal => None,
                    LineStyle::Selected => Some(style::Attribute::Reverse),
                    LineStyle::Dim => Some(style::Attribute::Dim),
                };
                if let Some(a) = attr {
                    out.queue(style::SetAttribute(a))?;
                }
                out.queue(style::Print(pad(text)))?;
                if attr.is_some() {
                    out.queue(style::SetAttribute(style::Attribute::Reset))?;
                }
            }
            None => {
                out.queue(style::Print(pad("")))?;
            }
        }
    }
    Ok(())
}

/// Link hint badges: `(col, row, label)`, drawn over the image.
pub fn draw_hint_labels<'a>(
    out: &mut impl Write,
    labels: impl IntoIterator<Item = (u16, u16, &'a str)>,
) -> io::Result<()> {
    out.queue(style::SetAttribute(style::Attribute::Reverse))?
        .queue(style::SetAttribute(style::Attribute::Bold))?;
    for (col, row, label) in labels {
        out.queue(cursor::MoveTo(col, row))?
            .queue(style::Print(label))?;
    }
    out.queue(style::SetAttribute(style::Attribute::Reset))?;
    Ok(())
}

/// Blank `(col, row, len)` cell runs, with the same space/U+2800 alternation as
/// `clear_rows` so tmux always forwards the write.
pub fn blank_cells(out: &mut impl Write, cells: &[(u16, u16, usize)]) -> io::Result<()> {
    let braille = !BLANK_TOGGLE.fetch_xor(true, Ordering::Relaxed);
    let blank = if braille { "\u{2800}" } else { " " };
    for &(col, row, len) in cells {
        out.queue(cursor::MoveTo(col, row))?;
        out.write_all(blank.repeat(len).as_bytes())?;
    }
    Ok(())
}

pub fn draw_status(out: &mut impl Write, g: Geometry, left: &str, right: &str) -> io::Result<()> {
    let width = g.cols as usize;
    let text = fit_status(left, right, width);
    out.queue(cursor::MoveTo(0, g.rows.saturating_sub(1)))?
        .queue(style::SetAttribute(style::Attribute::Reverse))?
        .queue(style::Print(text))?
        .queue(style::SetAttribute(style::Attribute::Reset))?;
    Ok(())
}

/// Left text, right text right-aligned, truncated (left first loses) to `width` chars.
pub fn fit_status(left: &str, right: &str, width: usize) -> String {
    let r: Vec<char> = right.chars().collect();
    if r.len() >= width {
        return r[r.len() - width..].iter().collect();
    }
    let room = width - r.len();
    let mut l: Vec<char> = left.chars().take(room).collect();
    l.resize(room, ' ');
    l.into_iter().chain(r).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn status_fits() {
        assert_eq!(fit_status("ab", "12", 6), "ab  12");
        assert_eq!(fit_status("abcdef", "12", 6), "abcd12");
        assert_eq!(fit_status("a", "123456789", 4), "6789");
    }
}
