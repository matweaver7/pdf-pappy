//! Picks kitty graphics replies (`ESC _ G <keys> ; <message> ESC \`) out of
//! the key stream.
//!
//! The terminal's replies arrive on stdin like typed input, and crossterm
//! parses them as keys: Alt-`_`, then one key per character, then Alt-`\`.
//! Left alone, the `G` would jump to the last page. `ReplyFilter` sees every
//! key event first and swallows anything between those two markers.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::time::{Duration, Instant};

/// Longest reply kept; anything longer is swallowed and dropped.
const MAX_LEN: usize = 512;
/// A reply arrives in one burst. If the closing marker hasn't shown up by
/// then, the opening one was a real Alt-`_`: stop swallowing keys.
const STALE: Duration = Duration::from_millis(200);

#[derive(Debug, PartialEq, Eq)]
pub enum Feed {
    /// Not part of a reply: handle it as a key.
    Pass,
    /// Part of a reply still arriving.
    Swallowed,
    /// A complete reply.
    Reply(Reply),
}

/// A kitty graphics reply, e.g. `i=200;OK` or `i=200;ENOENT:...`.
#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    pub id: Option<u32>,
    pub message: String,
}

impl Reply {
    pub fn ok(&self) -> bool {
        self.message == "OK"
    }

    fn parse(body: &str) -> Reply {
        // `G` + comma-separated keys + `;` + message.
        let body = body.strip_prefix('G').unwrap_or(body);
        let (keys, message) = body.split_once(';').unwrap_or((body, ""));
        let id = keys
            .split(',')
            .find_map(|kv| kv.strip_prefix("i="))
            .and_then(|v| v.parse().ok());
        Reply {
            id,
            message: message.to_string(),
        }
    }
}

#[derive(Default)]
pub struct ReplyFilter {
    /// Inside a reply: the body so far, and when it started.
    open: Option<(String, Instant)>,
    /// The previous key was a bare Esc (the closing `ESC \` split in two).
    esc: bool,
}

impl ReplyFilter {
    pub fn feed(&mut self, ev: &KeyEvent) -> Feed {
        if ev.kind == KeyEventKind::Release {
            return if self.open.is_some() {
                Feed::Swallowed
            } else {
                Feed::Pass
            };
        }
        let alt = ev.modifiers.contains(KeyModifiers::ALT);
        if self.open.as_ref().is_some_and(|(_, t)| t.elapsed() > STALE) {
            self.open = None;
        }
        let Some((body, _)) = &mut self.open else {
            if alt && ev.code == KeyCode::Char('_') {
                self.open = Some((String::new(), Instant::now()));
                self.esc = false;
                return Feed::Swallowed;
            }
            return Feed::Pass;
        };
        let closing = match ev.code {
            KeyCode::Char('\\') => alt || self.esc,
            _ => false,
        };
        self.esc = ev.code == KeyCode::Esc;
        if closing {
            let reply = Reply::parse(body);
            self.open = None;
            return Feed::Reply(reply);
        }
        if let KeyCode::Char(c) = ev.code
            && body.len() < MAX_LEN
        {
            body.push(c);
        }
        Feed::Swallowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    /// Key events as crossterm parses `bytes` (printable chars only, plus ESC).
    fn keys(bytes: &str) -> Vec<KeyEvent> {
        let mut out = Vec::new();
        let mut it = bytes.chars().peekable();
        while let Some(c) = it.next() {
            if c == '\x1b' {
                match it.next() {
                    Some(n) => out.push(key(KeyCode::Char(n), KeyModifiers::ALT)),
                    None => out.push(key(KeyCode::Esc, KeyModifiers::NONE)),
                }
            } else {
                let m = if c.is_uppercase() {
                    KeyModifiers::SHIFT
                } else {
                    KeyModifiers::NONE
                };
                out.push(key(KeyCode::Char(c), m));
            }
        }
        out
    }

    fn run(f: &mut ReplyFilter, evs: &[KeyEvent]) -> Vec<Feed> {
        evs.iter().map(|e| f.feed(e)).collect()
    }

    #[test]
    fn ok_reply_is_swallowed_and_parsed() {
        let mut f = ReplyFilter::default();
        let out = run(&mut f, &keys("\x1b_Gi=200;OK\x1b\\"));
        let (last, rest) = out.split_last().unwrap();
        assert!(rest.iter().all(|r| *r == Feed::Swallowed));
        assert_eq!(
            *last,
            Feed::Reply(Reply {
                id: Some(200),
                message: "OK".into()
            })
        );
    }

    #[test]
    fn error_reply() {
        let mut f = ReplyFilter::default();
        let out = run(&mut f, &keys("\x1b_Gi=201,p=3;ENOENT:no such image\x1b\\"));
        let Some(Feed::Reply(r)) = out.last() else {
            panic!("no reply: {out:?}");
        };
        assert_eq!(r.id, Some(201));
        assert!(!r.ok());
        assert_eq!(r.message, "ENOENT:no such image");
    }

    #[test]
    fn ordinary_keys_pass() {
        let mut f = ReplyFilter::default();
        assert!(run(&mut f, &keys("jjkG")).iter().all(|r| *r == Feed::Pass));
    }

    #[test]
    fn keys_after_a_reply_pass() {
        let mut f = ReplyFilter::default();
        run(&mut f, &keys("\x1b_Gi=200;OK\x1b\\"));
        assert_eq!(f.feed(&keys("j")[0]), Feed::Pass);
    }

    #[test]
    fn closing_marker_split_into_esc_and_backslash() {
        let mut f = ReplyFilter::default();
        let mut evs = keys("\x1b_Gi=200;OK");
        evs.push(key(KeyCode::Esc, KeyModifiers::NONE));
        evs.push(key(KeyCode::Char('\\'), KeyModifiers::NONE));
        assert!(matches!(run(&mut f, &evs).last(), Some(Feed::Reply(r)) if r.ok()));
    }

    #[test]
    fn overlong_reply_is_still_closed() {
        let mut f = ReplyFilter::default();
        let long = format!("\x1b_Gi=200;{}\x1b\\", "x".repeat(2 * MAX_LEN));
        assert!(matches!(
            run(&mut f, &keys(&long)).last(),
            Some(Feed::Reply(_))
        ));
        assert_eq!(f.feed(&keys("j")[0]), Feed::Pass);
    }
}
