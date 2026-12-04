//! Outline (table of contents) popup state: selection, scrolling, keys.
//! Pure: the caller supplies item positions and draws the result.

use crate::keys::Key;
use crate::nav::OutlineItem;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    None,
    Close,
    /// Jump to the item at this index (it has a destination).
    Jump(usize),
    /// Selected item has no destination.
    NoTarget,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Popup {
    pub sel: usize,
    /// First visible item.
    pub top: usize,
    count: Option<usize>,
    g: bool,
}

/// Lines of context kept above/below the selection when scrolling.
const CONTEXT: usize = 2;

impl Popup {
    /// `before_here[i]` is true when item `i`'s destination is at or before the
    /// top of the current view. The last such item starts selected.
    pub fn new(before_here: &[bool]) -> Popup {
        let sel = before_here.iter().rposition(|&b| b).unwrap_or(0);
        Popup {
            sel,
            top: 0,
            count: None,
            g: false,
        }
    }

    /// Status-bar text for pending input, e.g. "3" or "g".
    pub fn pending(&self) -> String {
        match (self.g, self.count) {
            (true, _) => "g".into(),
            (false, Some(c)) => c.to_string(),
            _ => String::new(),
        }
    }

    pub fn feed(&mut self, key: Key, items: &[OutlineItem], height: usize) -> Cmd {
        let n = items.len();
        if n == 0 {
            return Cmd::Close;
        }
        if let Key::Char(c @ '0'..='9') = key
            && !(c == '0' && self.count.is_none())
        {
            let d = c as usize - '0' as usize;
            self.count = Some(self.count.unwrap_or(0).saturating_mul(10).saturating_add(d));
            self.g = false;
            return Cmd::None;
        }
        let g = std::mem::take(&mut self.g);
        let had_count = self.count.is_some();
        let k = self.count.take().unwrap_or(1).max(1);
        let half = (height / 2).max(1);
        match key {
            Key::Char('j') | Key::Down | Key::Ctrl('n') => self.sel = (self.sel + k).min(n - 1),
            Key::Char('k') | Key::Up | Key::Ctrl('p') => self.sel = self.sel.saturating_sub(k),
            Key::Ctrl('d') | Key::PageDown => self.sel = (self.sel + half * k).min(n - 1),
            Key::Ctrl('u') | Key::PageUp => self.sel = self.sel.saturating_sub(half * k),
            Key::Char('g') if g => self.sel = 0,
            Key::Char('g') => self.g = true,
            Key::Char('G') if had_count => self.sel = (k - 1).min(n - 1),
            Key::Char('G') => self.sel = n - 1,
            Key::Enter => {
                return if items[self.sel].dest.is_some() {
                    Cmd::Jump(self.sel)
                } else {
                    Cmd::NoTarget
                };
            }
            Key::Esc | Key::Char('q') | Key::Char('t') | Key::Ctrl('c') => return Cmd::Close,
            _ => {}
        }
        self.scroll(n, height);
        Cmd::None
    }

    /// Keep the selection visible with a little context.
    pub fn scroll(&mut self, n: usize, height: usize) {
        let height = height.max(1);
        let ctx = CONTEXT.min(height.saturating_sub(1) / 2);
        if self.sel < self.top + ctx {
            self.top = self.sel.saturating_sub(ctx);
        } else if self.sel + ctx >= self.top + height {
            self.top = self.sel + ctx + 1 - height;
        }
        self.top = self.top.min(n.saturating_sub(height));
    }

    /// After a reload: keep the same title selected if it still exists,
    /// otherwise the same index (clamped).
    pub fn reselect(&mut self, old: &[OutlineItem], new: &[OutlineItem], height: usize) {
        let title = old.get(self.sel).map(|i| i.title.as_str());
        if let Some(i) = title.and_then(|t| new.iter().position(|i| i.title == t)) {
            self.sel = i;
        } else {
            self.sel = self.sel.min(new.len().saturating_sub(1));
        }
        self.scroll(new.len(), height);
    }
}

/// One display line: indent by depth, title, page number right-aligned.
pub fn line(item: &OutlineItem, width: usize) -> String {
    let page = item
        .dest
        .map(|d| format!(" {}", d.page + 1))
        .unwrap_or_default();
    let indent = "  ".repeat(item.depth as usize);
    let room = width.saturating_sub(page.chars().count() + 1);
    let mut left: String = format!(" {indent}{}", item.title);
    if left.chars().count() > room {
        left = left
            .chars()
            .take(room.saturating_sub(1))
            .collect::<String>()
            + "…";
    }
    let pad = width.saturating_sub(left.chars().count() + page.chars().count());
    let mut s = left;
    s.push_str(&" ".repeat(pad));
    s.push_str(&page);
    s.chars().take(width).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::nav::Dest;

    fn items(n: usize) -> Vec<OutlineItem> {
        (0..n)
            .map(|i| OutlineItem {
                title: format!("S{i}"),
                depth: (i % 3) as u8,
                dest: Some(Dest {
                    page: i,
                    x: None,
                    y: None,
                }),
            })
            .collect()
    }

    #[test]
    fn initial_selection_is_last_item_before_here() {
        assert_eq!(Popup::new(&[true, true, false, false]).sel, 1);
        assert_eq!(Popup::new(&[false, false]).sel, 0);
        assert_eq!(Popup::new(&[]).sel, 0);
    }

    #[test]
    fn movement_counts_and_ends() {
        let it = items(10);
        let mut p = Popup::new(&[]);
        let keys = |p: &mut Popup, ks: &[Key]| ks.iter().map(|&k| p.feed(k, &it, 5)).last();
        keys(&mut p, &[Key::Char('j'), Key::Char('j')]);
        assert_eq!(p.sel, 2);
        keys(&mut p, &[Key::Char('3'), Key::Char('j')]);
        assert_eq!(p.sel, 5);
        keys(&mut p, &[Key::Char('G')]);
        assert_eq!(p.sel, 9);
        keys(&mut p, &[Key::Char('g'), Key::Char('g')]);
        assert_eq!(p.sel, 0);
        keys(&mut p, &[Key::Char('k')]);
        assert_eq!(p.sel, 0);
        keys(&mut p, &[Key::Char('4'), Key::Char('G')]);
        assert_eq!(p.sel, 3);
        keys(&mut p, &[Key::Ctrl('d')]);
        assert_eq!(p.sel, 5);
        assert_eq!(p.feed(Key::Enter, &it, 5), Cmd::Jump(5));
        assert_eq!(p.feed(Key::Esc, &it, 5), Cmd::Close);
        assert_eq!(p.feed(Key::Char('t'), &it, 5), Cmd::Close);
    }

    #[test]
    fn enter_on_item_without_dest() {
        let mut it = items(2);
        it[1].dest = None;
        let mut p = Popup::new(&[true, true]);
        assert_eq!(p.feed(Key::Enter, &it, 5), Cmd::NoTarget);
    }

    #[test]
    fn scrolling_keeps_context() {
        let it = items(20);
        let mut p = Popup::new(&[]);
        for _ in 0..7 {
            p.feed(Key::Char('j'), &it, 5);
        }
        // sel 7, height 5, 2 lines of context below → top = 7 + 2 + 1 - 5 = 5
        assert_eq!((p.sel, p.top), (7, 5));
        p.feed(Key::Char('G'), &it, 5);
        assert_eq!(p.top, 15);
        p.feed(Key::Char('k'), &it, 5);
        assert_eq!(p.top, 15, "no scroll while within context");
    }

    #[test]
    fn reselect_by_title_then_index() {
        let old = items(5);
        let mut p = Popup::new(&[true, true, true, false, false]);
        assert_eq!(p.sel, 2);
        let mut new = items(5);
        new.insert(
            0,
            OutlineItem {
                title: "New".into(),
                depth: 0,
                dest: None,
            },
        );
        p.reselect(&old, &new, 10);
        assert_eq!(p.sel, 3, "followed S2");
        let renamed: Vec<OutlineItem> = items(2)
            .into_iter()
            .map(|mut i| {
                i.title += "x";
                i
            })
            .collect();
        p.reselect(&new, &renamed, 10);
        assert_eq!(p.sel, 1, "clamped index");
    }

    #[test]
    fn line_layout() {
        let it = OutlineItem {
            title: "Method".into(),
            depth: 1,
            dest: Some(Dest {
                page: 11,
                x: None,
                y: None,
            }),
        };
        assert_eq!(line(&it, 20), "   Method         12");
        let long = OutlineItem {
            title: "A very long section title".into(),
            ..it
        };
        let l = line(&long, 16);
        assert_eq!(l.chars().count(), 16);
        assert!(l.contains('…') && l.ends_with(" 12"));
        assert_eq!(
            line(&OutlineItem { dest: None, ..long }, 8).chars().count(),
            8
        );
    }
}
