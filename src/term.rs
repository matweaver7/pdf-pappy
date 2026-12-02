//! Terminal setup/teardown, geometry detection, and screen primitives.

use crate::view::Geometry;
use crossterm::{QueueableCommand, cursor, event, style, terminal};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Puts the terminal into viewer mode; restores it on drop, on panic, and via
/// `restore()` from any exit path.
pub struct Guard;

impl Guard {
    pub fn enter() -> io::Result<Guard> {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore();
            prev(info);
        }));
        enter_mode()?;
        Ok(Guard)
    }
}

fn enter_mode() -> io::Result<()> {
    terminal::enable_raw_mode()?;
    ACTIVE.store(true, Ordering::SeqCst);
    let mut out = io::stdout();
    out.queue(terminal::EnterAlternateScreen)?
        .queue(cursor::Hide)?
        .queue(terminal::DisableLineWrap)?
        .queue(event::EnableFocusChange)?
        .queue(terminal::Clear(terminal::ClearType::All))?;
    out.flush()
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
/// survives in iTerm2's cells after we leave.
pub fn restore() {
    if !ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = io::stdout();
    if let Ok((cols, rows)) = terminal::size() {
        let _ = clear_rows(&mut out, cols, rows);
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
        None if !from_cli && cw < 12.0 => 2.0,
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
    let mut rows: Vec<String> = vec![" pdfview — keys".into(), String::new()];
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
