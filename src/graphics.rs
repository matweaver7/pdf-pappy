//! Inline image protocols — iTerm2 (OSC 1337) and kitty graphics (APC G,
//! Unicode placeholders) — and tmux DCS passthrough.
//!
//! This is the only module that knows the wire format of the graphics protocols.

use crate::diacritics::DIACRITICS;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

/// Max base64 characters per `FilePart` chunk. Keeps each tmux passthrough
/// sequence small so tmux never has to buffer a multi-megabyte DCS string.
pub const CHUNK: usize = 4096;

/// The kitty image IDs pappy uses. Two, alternated, so a new frame is fully
/// transmitted before the old one's placeholders are overwritten. They are
/// sent as 256-colour indices, so must be < 256; kept above 15 so nothing
/// rewrites them as basic ANSI colours along the way.
pub const KITTY_IDS: [u32; 2] = [200, 201];

/// U+10EEEE, the kitty image placeholder character.
const PLACEHOLDER: char = '\u{10EEEE}';

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Protocol {
    /// iTerm2 inline images (OSC 1337): iTerm2, WezTerm, Konsole, …
    Iterm,
    /// kitty graphics with Unicode placeholders: kitty, Ghostty
    Kitty,
}

#[derive(Debug, Clone, Copy)]
pub struct Encoder {
    pub protocol: Protocol,
    pub tmux: bool,
    pub multipart: bool,
}

impl Encoder {
    /// Whether `image` takes `at` in outer-terminal coordinates (the pane's
    /// offset added) rather than pane coordinates.
    pub fn outer_coords(&self) -> bool {
        self.tmux && self.protocol == Protocol::Iterm
    }

    /// Encode `png` as an inline image occupying exactly `cols`×`rows` cells
    /// with its top-left at `at` (0-based col, row). `id` is one of
    /// `KITTY_IDS` (ignored by iTerm2).
    ///
    /// For iTerm2, `at` is in the coordinates of the terminal that
    /// *interprets* the image: the pane when not in tmux, the outer terminal
    /// when in tmux (see `outer_coords`). tmux writes passthrough bytes
    /// wherever the outer cursor happens to be, and after each passthrough it
    /// resets its cursor state, so the cursor move is carried *inside* the
    /// envelope that starts and the one that finishes the image.
    ///
    /// For kitty, the image data goes through passthrough with no position;
    /// it is shown by placeholder characters written as ordinary text at `at`
    /// in pane coordinates, which tmux handles like any other text.
    pub fn image(&self, png: &[u8], cols: u16, rows: u16, at: (u16, u16), id: u32) -> Vec<u8> {
        match self.protocol {
            Protocol::Iterm => self.iterm_image(png, cols, rows, at),
            Protocol::Kitty => self.kitty_image(png, cols, rows, at, id),
        }
    }

    /// Free the terminal-side image `id` (kitty only; empty for iTerm2,
    /// whose images live in the cells and go when the cells are overwritten).
    pub fn release(&self, id: u32) -> Vec<u8> {
        let mut out = Vec::new();
        if self.protocol == Protocol::Kitty {
            self.wrap(
                &mut out,
                format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\").as_bytes(),
            );
        }
        out
    }

    /// Bytes to send on exit/suspend so no image data lingers in the terminal.
    pub fn teardown(&self) -> Vec<u8> {
        KITTY_IDS.iter().flat_map(|&id| self.release(id)).collect()
    }

    fn kitty_image(&self, png: &[u8], cols: u16, rows: u16, at: (u16, u16), id: u32) -> Vec<u8> {
        // Row numbers are encoded by diacritics, so the table caps the height.
        let rows = rows.min(DIACRITICS.len() as u16);
        let b64 = B64.encode(png);
        let mut out = Vec::with_capacity(b64.len() + b64.len() / CHUNK * 32 + 256);
        let chunks: Vec<&[u8]> = b64.as_bytes().chunks(CHUNK).collect();
        for (i, chunk) in chunks.iter().enumerate() {
            let more = u8::from(i + 1 < chunks.len());
            // a=T,U=1: transmit and create a virtual placement of cols×rows
            // cells, shown wherever placeholders for `id` appear. q=2: no
            // replies, which would otherwise arrive on stdin as keystrokes.
            let keys = if i == 0 {
                format!("a=T,U=1,f=100,i={id},c={cols},r={rows},q=2,m={more}")
            } else {
                format!("q=2,m={more}")
            };
            let mut seq = format!("\x1b_G{keys};").into_bytes();
            seq.extend_from_slice(chunk);
            seq.extend_from_slice(b"\x1b\\");
            self.wrap(&mut out, &seq);
        }
        out.extend_from_slice(&placeholders(cols, rows, at, id));
        out
    }

    /// Wrap `seq` for tmux if needed.
    fn wrap(&self, out: &mut Vec<u8>, seq: &[u8]) {
        if self.tmux {
            tmux_wrap_into(out, seq);
        } else {
            out.extend_from_slice(seq);
        }
    }

    fn iterm_image(&self, png: &[u8], cols: u16, rows: u16, at: (u16, u16)) -> Vec<u8> {
        let b64 = B64.encode(png);
        let args = format!(
            "inline=1;size={};width={cols};height={rows};preserveAspectRatio=1;doNotMoveCursor=1",
            png.len()
        );
        let cup = format!("\x1b[{};{}H", at.1 + 1, at.0 + 1).into_bytes();
        let mut out = Vec::with_capacity(b64.len() + b64.len() / CHUNK * 32 + 256);
        if self.multipart {
            self.seq(
                &mut out,
                &cup,
                format!("1337;MultipartFile={args}").as_bytes(),
            );
            for chunk in b64.as_bytes().chunks(CHUNK) {
                let mut body = b"1337;FilePart=".to_vec();
                body.extend_from_slice(chunk);
                self.seq(&mut out, b"", &body);
            }
            self.seq(&mut out, &cup, b"1337;FileEnd");
        } else {
            let mut body = format!("1337;File={args}:").into_bytes();
            body.extend_from_slice(b64.as_bytes());
            self.seq(&mut out, &cup, &body);
        }
        out
    }

    /// Append `prefix` + `ESC ] body BEL` as one unit, wrapped for tmux if needed.
    fn seq(&self, out: &mut Vec<u8>, prefix: &[u8], body: &[u8]) {
        let mut seq = Vec::with_capacity(prefix.len() + body.len() + 3);
        seq.extend_from_slice(prefix);
        seq.extend_from_slice(&[ESC, b']']);
        seq.extend_from_slice(body);
        seq.push(BEL);
        self.wrap(out, &seq);
    }
}

/// Placeholder text for image `id`: one row of `cols` U+10EEEE per image row,
/// coloured with `id`. The first cell of each row carries the row and column
/// (0) diacritics; the rest inherit row, column+1 and id from their left
/// neighbour, which keeps this to a few bytes per cell.
fn placeholders(cols: u16, rows: u16, at: (u16, u16), id: u32) -> Vec<u8> {
    let mut s = String::with_capacity(rows as usize * (cols as usize * 4 + 24));
    let col0 = char::from_u32(DIACRITICS[0]).expect("valid diacritic");
    let rest: String = std::iter::repeat_n(PLACEHOLDER, cols.saturating_sub(1) as usize).collect();
    for r in 0..rows {
        let row = char::from_u32(DIACRITICS[r as usize]).expect("valid diacritic");
        s.push_str(&format!(
            "\x1b[{};{}H\x1b[38;5;{id}m",
            at.1 + r + 1,
            at.0 + 1
        ));
        s.push(PLACEHOLDER);
        s.push(row);
        s.push(col0);
        s.push_str(&rest);
        s.push_str("\x1b[39m");
    }
    s.into_bytes()
}

/// Wrap `seq` in tmux's DCS passthrough envelope: `ESC P tmux; … ESC \`,
/// doubling every ESC inside the payload.
pub fn tmux_wrap_into(out: &mut Vec<u8>, seq: &[u8]) {
    out.extend_from_slice(b"\x1bPtmux;");
    for &b in seq {
        if b == ESC {
            out.push(ESC);
        }
        out.push(b);
    }
    out.extend_from_slice(b"\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_wrap_doubles_escapes() {
        let mut out = Vec::new();
        tmux_wrap_into(&mut out, b"\x1b]1337;X\x07");
        assert_eq!(out, b"\x1bPtmux;\x1b\x1b]1337;X\x07\x1b\\");
    }

    #[test]
    fn single_file_plain() {
        let e = Encoder {
            protocol: Protocol::Iterm,
            tmux: false,
            multipart: false,
        };
        let out = e.image(b"abc", 10, 5, (2, 3), KITTY_IDS[0]);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(
            s,
            "\x1b[4;3H\x1b]1337;File=inline=1;size=3;width=10;height=5;preserveAspectRatio=1;doNotMoveCursor=1:YWJj\x07"
        );
    }

    #[test]
    fn multipart_chunks_and_wraps() {
        let e = Encoder {
            protocol: Protocol::Iterm,
            tmux: true,
            multipart: true,
        };
        let png = vec![0u8; CHUNK * 2]; // b64 ≈ 2.67 chunks → 3 parts
        let out = e.image(&png, 4, 2, (9, 0), KITTY_IDS[0]);
        let s = String::from_utf8(out).unwrap();
        assert_eq!(s.matches("\x1bPtmux;").count(), 1 + 3 + 1);
        assert_eq!(s.matches("FilePart=").count(), 3);
        assert!(s.contains(
            "\x1bPtmux;\x1b\x1b[1;10H\x1b\x1b]1337;MultipartFile=inline=1;size=8192;width=4;height=2"
        ));
        assert!(s.ends_with("\x1bPtmux;\x1b\x1b[1;10H\x1b\x1b]1337;FileEnd\x07\x1b\\"));
        // no un-doubled ESC inside any envelope payload
        for env in s.split("\x1bPtmux;").skip(1) {
            let payload = env.strip_suffix("\x1b\\").unwrap();
            assert!(!payload.replace("\x1b\x1b", "").contains('\x1b'));
        }
    }

    fn kitty(tmux: bool) -> Encoder {
        Encoder {
            protocol: Protocol::Kitty,
            tmux,
            multipart: true,
        }
    }

    #[test]
    fn kitty_plain_small() {
        let out = kitty(false).image(b"abc", 3, 2, (1, 4), 200);
        let s = String::from_utf8(out).unwrap();
        let p = '\u{10EEEE}';
        assert_eq!(
            s,
            format!(
                "\x1b_Ga=T,U=1,f=100,i=200,c=3,r=2,q=2,m=0;YWJj\x1b\\\
                 \x1b[5;2H\x1b[38;5;200m{p}\u{305}\u{305}{p}{p}\x1b[39m\
                 \x1b[6;2H\x1b[38;5;200m{p}\u{30D}\u{305}{p}{p}\x1b[39m"
            )
        );
    }

    #[test]
    fn kitty_chunks_in_tmux() {
        let png = vec![0u8; CHUNK * 2]; // 3 chunks
        let s = String::from_utf8(kitty(true).image(&png, 2, 1, (0, 0), 201)).unwrap();
        assert_eq!(s.matches("\x1bPtmux;").count(), 3);
        assert!(s.starts_with("\x1bPtmux;\x1b\x1b_Ga=T,U=1,f=100,i=201,c=2,r=1,q=2,m=1;"));
        assert_eq!(s.matches("\x1b\x1b_Gq=2,m=1;").count(), 1);
        assert_eq!(s.matches("\x1b\x1b_Gq=2,m=0;").count(), 1);
        // Placeholders are plain text after the last envelope, not wrapped.
        let tail = s.rsplit("\x1b\\").next().unwrap();
        assert!(tail.starts_with("\x1b[1;1H\x1b[38;5;201m\u{10EEEE}"));
    }

    #[test]
    fn kitty_rows_capped_by_diacritics() {
        let s = String::from_utf8(kitty(false).image(b"a", 1, 400, (0, 0), 200)).unwrap();
        assert!(s.contains("r=297,"));
        assert_eq!(s.matches('\u{10EEEE}').count(), 297);
    }

    #[test]
    fn release_and_teardown() {
        assert_eq!(kitty(false).release(200), b"\x1b_Ga=d,d=I,i=200,q=2\x1b\\");
        assert_eq!(
            kitty(true).release(201),
            b"\x1bPtmux;\x1b\x1b_Ga=d,d=I,i=201,q=2\x1b\x1b\\\x1b\\"
        );
        assert_eq!(
            kitty(false).teardown().len(),
            2 * kitty(false).release(200).len()
        );
        let iterm = Encoder {
            protocol: Protocol::Iterm,
            tmux: false,
            multipart: true,
        };
        assert!(iterm.teardown().is_empty());
    }
}
