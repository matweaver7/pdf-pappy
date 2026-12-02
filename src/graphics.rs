//! iTerm2 inline image protocol (OSC 1337) and tmux DCS passthrough.
//!
//! This is the only module that knows the wire format of the graphics protocol.

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;

/// Max base64 characters per `FilePart` chunk. Keeps each tmux passthrough
/// sequence small so tmux never has to buffer a multi-megabyte DCS string.
pub const CHUNK: usize = 4096;

#[derive(Debug, Clone, Copy)]
pub struct Encoder {
    pub tmux: bool,
    pub multipart: bool,
}

impl Encoder {
    /// Encode `png` as an inline image occupying exactly `cols`×`rows` cells
    /// with its top-left at `at` (0-based col, row).
    ///
    /// `at` is in the coordinates of the terminal that *interprets* the
    /// image: the pane when not in tmux, the outer terminal (iTerm2) when in
    /// tmux. tmux writes passthrough bytes wherever the outer cursor happens
    /// to be, and after each passthrough it resets its cursor state, so the
    /// cursor move is carried *inside* the envelope that starts and the one
    /// that finishes the image.
    pub fn image(&self, png: &[u8], cols: u16, rows: u16, at: (u16, u16)) -> Vec<u8> {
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
        if self.tmux {
            tmux_wrap_into(out, &seq);
        } else {
            out.extend_from_slice(&seq);
        }
    }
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
            tmux: false,
            multipart: false,
        };
        let out = e.image(b"abc", 10, 5, (2, 3));
        let s = String::from_utf8(out).unwrap();
        assert_eq!(
            s,
            "\x1b[4;3H\x1b]1337;File=inline=1;size=3;width=10;height=5;preserveAspectRatio=1;doNotMoveCursor=1:YWJj\x07"
        );
    }

    #[test]
    fn multipart_chunks_and_wraps() {
        let e = Encoder {
            tmux: true,
            multipart: true,
        };
        let png = vec![0u8; CHUNK * 2]; // b64 ≈ 2.67 chunks → 3 parts
        let out = e.image(&png, 4, 2, (9, 0));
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
}
