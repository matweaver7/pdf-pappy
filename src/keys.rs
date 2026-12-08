//! Key parsing. Bindings follow tdf's layout (see `HELP`), plus count
//! prefixes (`5l`) and a few extras that don't conflict.

pub use crate::view::Dir;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Ctrl(char),
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Backspace,
    Enter,
    Esc,
    /// Also what terminals send for Ctrl-I.
    Tab,
}

impl Key {
    pub fn from_event(ev: KeyEvent) -> Option<Key> {
        if ev.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
        Some(match ev.code {
            KeyCode::Char(c) if ctrl => Key::Ctrl(c.to_ascii_lowercase()),
            KeyCode::Char(c) => Key::Char(c),
            KeyCode::Up => Key::Up,
            KeyCode::Down => Key::Down,
            KeyCode::Left => Key::Left,
            KeyCode::Right => Key::Right,
            KeyCode::PageUp => Key::PageUp,
            KeyCode::PageDown => Key::PageDown,
            KeyCode::Backspace => Key::Backspace,
            KeyCode::Esc => Key::Esc,
            KeyCode::Enter => Key::Enter,
            KeyCode::Tab => Key::Tab,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Next(usize),
    Prev(usize),
    /// 1-based page number.
    Goto(usize),
    /// `hjkl` / arrows: pan `step` (a fraction of the viewport, count
    /// applied) if the page overflows that way, else flip `n` pages.
    Scroll {
        dir: Dir,
        step: f64,
        n: usize,
    },
    /// Jump to an edge of the page: top / bottom / left / right.
    Edge(Edge),
    Zoom(f64),
    ToggleFill,
    ToggleCrop,
    ToggleInvert,
    ToggleStatus,
    Rotate,
    Reload,
    Redraw,
    Help,
    /// Jumplist back / forward by N.
    JumpBack(usize),
    JumpForward(usize),
    /// Open the outline popup.
    Outline,
    /// Enter link hint mode.
    FollowLink,
    Suspend,
    NotYet(&'static str),
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

pub const HELP: &[(&str, &str)] = &[
    (
        "j, k, down, up",
        "scroll down / up; at the page edge, next / previous page",
    ),
    (
        "l, h, right, left",
        "scroll right / left; next / previous page if the width fits",
    ),
    ("J, L / K, H", "next / previous page"),
    ("space, PgDn / Bksp, PgUp", "next / previous page"),
    ("g<number><Enter>", "go to page"),
    ("gg, G", "top / bottom of page"),
    ("0, $", "left / right edge of page"),
    ("z", "toggle fill-width / fit-page"),
    ("o, O  (+, -)", "zoom in / out"),
    ("c", "auto-crop margins"),
    ("i", "invert colours"),
    ("r", "rotate 90°"),
    ("f", "full screen (hide status bar)"),
    ("t", "table of contents (j/k, Enter jumps, Esc closes)"),
    ("F", "follow a link: type its label (Esc cancels)"),
    (
        "Ctrl-O, Ctrl-I (Tab)",
        "jump back / forward (after links, contents, g/G)",
    ),
    ("Ctrl-R", "reload now (reloads are automatic)"),
    ("Ctrl-L", "redraw"),
    ("Ctrl-Z", "suspend"),
    ("?", "this help"),
    ("q, Esc, Ctrl-C", "quit (Ctrl-C works from anywhere)"),
    (
        "<count>",
        "prefix: 5J = forward 5 pages, 3j = 3 steps, 12G = page 12",
    ),
];

#[derive(Debug)]
pub struct Parser {
    count: Option<usize>,
    /// `Some(digits)` after `g`: collecting a page number.
    goto: Option<String>,
    /// Pan distance per keypress, as a fraction of the visible viewport.
    pan_step: f64,
}

/// Default pan step: 10% of the visible viewport per keypress.
pub const DEFAULT_PAN: f64 = 0.1;

impl Default for Parser {
    fn default() -> Self {
        Parser::new(DEFAULT_PAN)
    }
}
const NO_SEARCH: &str = "search isn't implemented yet (see ROADMAP.md)";

impl Parser {
    pub fn new(pan_step: f64) -> Self {
        Parser {
            count: None,
            goto: None,
            pan_step,
        }
    }

    /// Pending input for the status bar (e.g. "12" or "go to page: 4").
    pub fn pending(&self) -> String {
        match (&self.goto, self.count) {
            (Some(d), _) => format!("go to page: {d}_"),
            (None, Some(c)) => c.to_string(),
            (None, None) => String::new(),
        }
    }

    pub fn feed(&mut self, key: Key) -> Option<Action> {
        if let Some(digits) = &mut self.goto {
            match key {
                Key::Char(c @ '0'..='9') => {
                    digits.push(c);
                    return None;
                }
                Key::Backspace => {
                    digits.pop();
                    return None;
                }
                Key::Char('g') if digits.is_empty() => {
                    self.goto = None;
                    return Some(Action::Edge(Edge::Top));
                }
                Key::Enter => {
                    let n = digits.parse().ok();
                    self.goto = None;
                    return n.map(Action::Goto);
                }
                _ => {
                    self.goto = None; // anything else cancels
                    return None;
                }
            }
        }

        if let Key::Char(c @ '0'..='9') = key {
            // A bare '0' is "left edge"; a '0' after other digits extends the count.
            if !(c == '0' && self.count.is_none()) {
                let d = c as usize - '0' as usize;
                self.count = Some(self.count.unwrap_or(0).saturating_mul(10).saturating_add(d));
                return None;
            }
        }
        let had_count = self.count.is_some();
        let n = self.count.take().unwrap_or(1).max(1);
        let nf = n as f64;
        let step = self.pan_step * nf;
        let scroll = |dir| Action::Scroll { dir, step, n };
        Some(match key {
            Key::Char('j') | Key::Down => scroll(Dir::Down),
            Key::Char('k') | Key::Up => scroll(Dir::Up),
            Key::Char('l') | Key::Right => scroll(Dir::Right),
            Key::Char('h') | Key::Left => scroll(Dir::Left),
            Key::Char('J') | Key::Char('L') | Key::Char(' ') | Key::PageDown => Action::Next(n),
            Key::Char('K') | Key::Char('H') | Key::PageUp | Key::Backspace => Action::Prev(n),
            Key::Char('g') => {
                self.goto = Some(String::new());
                return None;
            }
            Key::Char('G') if had_count => Action::Goto(n),
            Key::Char('G') => Action::Edge(Edge::Bottom),
            Key::Char('0') => Action::Edge(Edge::Left),
            Key::Char('$') => Action::Edge(Edge::Right),
            Key::Char('o') | Key::Char('+') | Key::Char('=') => {
                Action::Zoom(crate::view::ZOOM_STEP.powi(n as i32))
            }
            Key::Char('O') | Key::Char('-') => {
                Action::Zoom(crate::view::ZOOM_STEP.powi(-(n as i32)))
            }
            Key::Char('z') => Action::ToggleFill,
            Key::Char('c') => Action::ToggleCrop,
            Key::Char('i') => Action::ToggleInvert,
            Key::Char('f') => Action::ToggleStatus,
            Key::Char('r') => Action::Rotate,
            Key::Char('?') => Action::Help,
            Key::Char('t') => Action::Outline,
            Key::Char('F') => Action::FollowLink,
            Key::Ctrl('o') => Action::JumpBack(n),
            Key::Tab | Key::Ctrl('i') => Action::JumpForward(n),
            Key::Char('/') | Key::Char('n') | Key::Char('N') => Action::NotYet(NO_SEARCH),
            Key::Ctrl('r') => Action::Reload,
            Key::Ctrl('l') => Action::Redraw,
            Key::Ctrl('z') => Action::Suspend,
            Key::Char('q') | Key::Ctrl('c') => Action::Quit,
            Key::Esc if !had_count => Action::Quit,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Key::*;

    fn run(keys: &[Key]) -> Vec<Action> {
        let mut p = Parser::default();
        keys.iter().filter_map(|&k| p.feed(k)).collect()
    }
    fn chars(s: &str) -> Vec<Action> {
        run(&s.chars().map(Char).collect::<Vec<_>>())
    }

    fn scroll(dir: Dir, n: usize) -> Action {
        Action::Scroll {
            dir,
            step: DEFAULT_PAN * n as f64,
            n,
        }
    }

    #[test]
    fn scroll_keys() {
        let want = vec![
            scroll(Dir::Left, 1),
            scroll(Dir::Down, 1),
            scroll(Dir::Up, 1),
            scroll(Dir::Right, 1),
        ];
        assert_eq!(chars("hjkl"), want);
        assert_eq!(run(&[Left, Down, Up, Right]), want);
        assert_eq!(chars("5l"), vec![scroll(Dir::Right, 5)]);
        assert_eq!(chars("12k"), vec![scroll(Dir::Up, 12)]);
    }

    #[test]
    fn page_keys() {
        assert_eq!(
            chars("JLKH "),
            vec![
                Action::Next(1),
                Action::Next(1),
                Action::Prev(1),
                Action::Prev(1),
                Action::Next(1)
            ]
        );
        assert_eq!(
            run(&[PageDown, PageUp, Backspace]),
            vec![Action::Next(1), Action::Prev(1), Action::Prev(1)]
        );
        assert_eq!(chars("5J"), vec![Action::Next(5)]);
        assert_eq!(chars("12H"), vec![Action::Prev(12)]);
    }

    #[test]
    fn g_goto_with_enter() {
        let mut keys: Vec<Key> = "g42".chars().map(Char).collect();
        keys.push(Enter);
        assert_eq!(run(&keys), vec![Action::Goto(42)]);
        // backspace edits, Esc cancels without quitting
        assert_eq!(
            run(&[Char('g'), Char('4'), Backspace, Char('7'), Enter]),
            vec![Action::Goto(7)]
        );
        assert_eq!(
            run(&[Char('g'), Char('4'), Esc, Char('L')]),
            vec![Action::Next(1)]
        );
        // g + Enter with no digits does nothing
        assert_eq!(run(&[Char('g'), Enter]), vec![]);
    }

    #[test]
    fn pending_shows_goto_prompt() {
        let mut p = Parser::default();
        p.feed(Char('g'));
        p.feed(Char('3'));
        assert_eq!(p.pending(), "go to page: 3_");
    }

    #[test]
    fn edges() {
        assert_eq!(
            chars("ggG0$"),
            vec![
                Action::Edge(Edge::Top),
                Action::Edge(Edge::Bottom),
                Action::Edge(Edge::Left),
                Action::Edge(Edge::Right)
            ]
        );
        assert_eq!(chars("20G"), vec![Action::Goto(20)]);
    }

    #[test]
    fn zoom() {
        assert_eq!(
            chars("oO"),
            vec![
                Action::Zoom(crate::view::ZOOM_STEP),
                Action::Zoom(1.0 / crate::view::ZOOM_STEP)
            ]
        );
    }

    #[test]
    fn pan_step_is_configurable_and_counts_multiply() {
        let mut p = Parser::new(0.25);
        assert_eq!(
            p.feed(Char('j')),
            Some(Action::Scroll {
                dir: Dir::Down,
                step: 0.25,
                n: 1
            })
        );
        p.feed(Char('4'));
        assert_eq!(
            p.feed(Char('h')),
            Some(Action::Scroll {
                dir: Dir::Left,
                step: 1.0,
                n: 4
            })
        );
    }

    #[test]
    fn toggles_and_misc() {
        assert_eq!(
            chars("zcifr?"),
            vec![
                Action::ToggleFill,
                Action::ToggleCrop,
                Action::ToggleInvert,
                Action::ToggleStatus,
                Action::Rotate,
                Action::Help
            ]
        );
        assert_eq!(
            run(&[Ctrl('r'), Ctrl('l'), Ctrl('z'), Ctrl('c')]),
            vec![
                Action::Reload,
                Action::Redraw,
                Action::Suspend,
                Action::Quit
            ]
        );
        assert_eq!(chars("/"), vec![Action::NotYet(NO_SEARCH)]);
    }

    #[test]
    fn navigation_keys() {
        assert_eq!(chars("tF"), vec![Action::Outline, Action::FollowLink]);
        assert_eq!(
            run(&[Ctrl('o'), Tab, Ctrl('i')]),
            vec![
                Action::JumpBack(1),
                Action::JumpForward(1),
                Action::JumpForward(1)
            ]
        );
        assert_eq!(
            run(&[Char('3'), Ctrl('o'), Char('2'), Tab]),
            vec![Action::JumpBack(3), Action::JumpForward(2)]
        );
    }

    #[test]
    fn esc_clears_count_then_quits() {
        assert_eq!(run(&[Char('5'), Esc, Char('L')]), vec![Action::Next(1)]);
        assert_eq!(run(&[Esc]), vec![Action::Quit]);
        assert_eq!(chars("q"), vec![Action::Quit]);
    }

    #[test]
    fn unknown_key_drops_count() {
        assert_eq!(chars("5xL"), vec![Action::Next(1)]);
    }
}
