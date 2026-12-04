//! Link hint mode: vimium-style labels on visible links. Pure maths and
//! state; `app.rs` draws and follows.

use crate::keys::Key;
use crate::nav::{Link, LinkTarget};
use crate::pdf::PageSize;
use crate::view::{CropBox, Layout, View};

/// Home row first, then the top row.
const ALPHABET: &[char] = &[
    'a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', 'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o', 'p',
];

/// `n` prefix-free labels, all the same length (1 char if they fit, else 2).
/// At most `ALPHABET.len()²`.
pub fn labels(n: usize) -> Vec<String> {
    let a = ALPHABET.len();
    if n <= a {
        return ALPHABET[..n].iter().map(|c| c.to_string()).collect();
    }
    let mut out = Vec::with_capacity(n.min(a * a));
    'outer: for &c1 in ALPHABET {
        for &c2 in ALPHABET {
            if out.len() == n {
                break 'outer;
            }
            out.push(format!("{c1}{c2}"));
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq)]
pub struct Hint {
    pub label: String,
    /// Cell position relative to the pane's top-left.
    pub col: u16,
    pub row: u16,
    /// Index into the page's link list.
    pub link: usize,
}

/// Visible links → labelled cell positions in reading order.
pub fn place(links: &[Link], view: &View, page: PageSize, crop: CropBox, l: &Layout) -> Vec<Hint> {
    let mut spots: Vec<(u16, u16, usize)> = Vec::new();
    for (i, link) in links.iter().enumerate() {
        let r = link.rect;
        let (ax, ay) = view.content_point(page, crop, Some(r.x0), Some(r.y0));
        let (bx, by) = view.content_point(page, crop, Some(r.x1), Some(r.y1));
        let (Some(ax), Some(ay), Some(bx), Some(by)) = (ax, ay, bx, by) else {
            continue;
        };
        // Content pixels; rotation may have swapped corners.
        let (x0, x1) = (ax.min(bx) * l.content_w, ax.max(bx) * l.content_w);
        let (y0, y1) = (ay.min(by) * l.content_h, ay.max(by) * l.content_h);
        if x1 <= l.ox || x0 >= l.ox + l.view_w || y1 <= l.oy || y0 >= l.oy + l.view_h {
            continue;
        }
        let fx = (x0.max(l.ox) - l.ox) / l.view_w.max(1.0);
        let fy = (y0.max(l.oy) - l.oy) / l.view_h.max(1.0);
        let col = l.col0 + ((fx * l.img_cols as f64) as u16).min(l.img_cols.saturating_sub(1));
        let row = l.row0 + ((fy * l.img_rows as f64) as u16).min(l.img_rows.saturating_sub(1));
        spots.push((row, col, i));
    }
    spots.sort();
    let names = labels(spots.len());
    let last_col = l.col0 + l.img_cols.saturating_sub(1);
    let mut out: Vec<Hint> = Vec::with_capacity(spots.len());
    for ((row, mut col, link), label) in spots.into_iter().zip(names) {
        // Keep a one-cell gap after the previous label on the same row so
        // neighbours ("d" "f") don't read as one label ("df").
        if let Some(prev) = out.last()
            && prev.row == row
        {
            col = col
                .max(prev.col + prev.label.len() as u16 + 1)
                .min(last_col);
        }
        out.push(Hint {
            label,
            col,
            row,
            link,
        });
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// Still typing; the set of visible labels may have changed.
    Narrowed,
    Cancel,
    Follow(usize),
}

#[derive(Debug, Clone, PartialEq)]
pub struct HintMode {
    pub hints: Vec<Hint>,
    pub typed: String,
}

impl HintMode {
    pub fn new(hints: Vec<Hint>) -> Self {
        HintMode {
            hints,
            typed: String::new(),
        }
    }

    pub fn visible(&self) -> impl Iterator<Item = &Hint> {
        self.hints
            .iter()
            .filter(|h| h.label.starts_with(&self.typed))
    }

    pub fn feed(&mut self, key: Key) -> Cmd {
        match key {
            Key::Esc | Key::Ctrl('c') => Cmd::Cancel,
            Key::Backspace => {
                if self.typed.pop().is_none() {
                    return Cmd::Cancel;
                }
                Cmd::Narrowed
            }
            Key::Char(c) => {
                self.typed.push(c.to_ascii_lowercase());
                let mut m = self.visible();
                match (m.next(), m.next()) {
                    (None, _) => Cmd::Cancel,
                    (Some(h), None) if h.label == self.typed => Cmd::Follow(h.link),
                    _ => Cmd::Narrowed,
                }
            }
            _ => Cmd::Cancel,
        }
    }
}

/// What following a URI should do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UriAction {
    Open,
    Refuse(String),
}

/// Only web and mail links are handed to `open`; anything else could launch
/// local files or apps.
pub fn check_uri(uri: &str) -> UriAction {
    let scheme = uri
        .split_once(':')
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default();
    match scheme.as_str() {
        "http" | "https" | "mailto" => UriAction::Open,
        "" => UriAction::Refuse("links without a scheme".into()),
        s => UriAction::Refuse(format!("{s}: links")),
    }
}

pub fn describe(t: &LinkTarget) -> String {
    match t {
        LinkTarget::Internal(d) => format!("page {}", d.page + 1),
        LinkTarget::Uri(u) => u.clone(),
        LinkTarget::Unsupported(k) => format!("{k} link"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nav::{Dest, PtRect};
    use crate::view::{Fit, Geometry};

    const LETTER: PageSize = PageSize { w: 612.0, h: 792.0 };
    const G: Geometry = Geometry {
        cols: 80,
        rows: 41,
        cell_w: 10.0,
        cell_h: 20.0,
        status_rows: 1,
    };

    fn link(x0: f64, y0: f64, x1: f64, y1: f64) -> Link {
        Link {
            rect: PtRect { x0, y0, x1, y1 },
            target: LinkTarget::Internal(Dest {
                page: 0,
                x: None,
                y: None,
            }),
        }
    }

    #[test]
    fn labels_are_prefix_free_and_same_length() {
        assert_eq!(labels(3), vec!["a", "s", "d"]);
        assert_eq!(labels(19).len(), 19);
        let l = labels(25);
        assert_eq!(l.len(), 25);
        assert!(l.iter().all(|s| s.len() == 2));
        for a in &l {
            for b in &l {
                assert!(a == b || !b.starts_with(a.as_str()));
            }
        }
        assert_eq!(labels(10_000).len(), 19 * 19);
        assert!(labels(0).is_empty());
    }

    #[test]
    fn place_fit_page_maps_to_cells_in_reading_order() {
        let v = View::new(0);
        let l = v.layout(LETTER, CropBox::FULL, G);
        // Fit page: 618x800 px image at col0 = 9, 62 cols × 40 rows.
        let links = [link(306.0, 396.0, 320.0, 410.0), link(0.0, 0.0, 10.0, 10.0)];
        let h = place(&links, &v, LETTER, CropBox::FULL, &l);
        assert_eq!(h.len(), 2);
        assert_eq!(
            (h[0].link, h[0].col, h[0].row, h[0].label.as_str()),
            (1, 9, 0, "a")
        );
        assert_eq!((h[1].link, h[1].col, h[1].row), (0, 9 + 31, 20));
    }

    #[test]
    fn neighbouring_labels_keep_a_gap() {
        let v = View::new(0);
        let l = v.layout(LETTER, CropBox::FULL, G);
        let links = [
            link(100.0, 100.0, 101.0, 101.0),
            link(101.0, 100.0, 102.0, 101.0),
        ];
        let h = place(&links, &v, LETTER, CropBox::FULL, &l);
        assert_eq!(h[0].row, h[1].row);
        assert_eq!(h[1].col, h[0].col + 2);
    }

    #[test]
    fn place_skips_links_outside_the_view() {
        let mut v = View::new(0);
        v.set_fit(Fit::Width);
        let l = v.layout(LETTER, CropBox::FULL, G);
        // Fill width shows the top ~612 pt of the page only.
        let links = [
            link(100.0, 700.0, 150.0, 710.0),
            link(100.0, 100.0, 150.0, 110.0),
        ];
        let h = place(&links, &v, LETTER, CropBox::FULL, &l);
        assert_eq!(h.iter().map(|h| h.link).collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn place_with_rotation_stays_inside_image() {
        let mut v = View::new(0);
        v.rotate();
        let l = v.layout(LETTER, CropBox::FULL, G);
        // Top-left of the page is the top-right after a 90° turn.
        let h = place(&[link(0.0, 0.0, 20.0, 20.0)], &v, LETTER, CropBox::FULL, &l);
        assert_eq!(h.len(), 1);
        assert!(h[0].col >= l.col0 + l.img_cols - 3 && h[0].col < l.col0 + l.img_cols);
        assert_eq!(h[0].row, l.row0);
    }

    #[test]
    fn typing_narrows_follows_and_cancels() {
        let hints: Vec<Hint> = labels(25)
            .into_iter()
            .enumerate()
            .map(|(i, label)| Hint {
                label,
                col: 0,
                row: 0,
                link: i,
            })
            .collect();
        let mut m = HintMode::new(hints.clone());
        assert_eq!(m.feed(Key::Char('s')), Cmd::Narrowed);
        assert_eq!(
            m.visible().count(),
            6,
            "sa..sl? only 25 labels: 19 'a*' + 6 's*'"
        );
        assert_eq!(m.feed(Key::Backspace), Cmd::Narrowed);
        assert_eq!(m.visible().count(), 25);
        m.feed(Key::Char('a'));
        assert_eq!(m.feed(Key::Char('d')), Cmd::Follow(2));
        let mut m = HintMode::new(hints.clone());
        assert_eq!(m.feed(Key::Char('z')), Cmd::Cancel);
        let mut m = HintMode::new(hints);
        assert_eq!(m.feed(Key::Esc), Cmd::Cancel);
        let mut one = HintMode::new(vec![Hint {
            label: "a".into(),
            col: 0,
            row: 0,
            link: 7,
        }]);
        assert_eq!(one.feed(Key::Char('A')), Cmd::Follow(7));
    }

    #[test]
    fn uri_allow_list() {
        assert_eq!(check_uri("https://example.com"), UriAction::Open);
        assert_eq!(check_uri("HTTP://x"), UriAction::Open);
        assert_eq!(check_uri("mailto:a@b.c"), UriAction::Open);
        assert_eq!(
            check_uri("file:///etc/passwd"),
            UriAction::Refuse("file: links".into())
        );
        assert!(matches!(check_uri("-a Calculator"), UriAction::Refuse(_)));
        assert!(matches!(
            check_uri("x-apple.systempreferences:foo"),
            UriAction::Refuse(_)
        ));
    }
}
