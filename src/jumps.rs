//! Vim-style jumplist: `Ctrl-O` back, `Ctrl-I` forward.
//!
//! `pos == entries.len()` means "at the tip" (not on an entry). After going
//! back, `pos` indexes the entry being shown.

use crate::view::Mark;

pub const CAP: usize = 100;

#[derive(Debug, Default)]
pub struct Jumplist {
    entries: Vec<Mark>,
    pos: usize,
}

impl Jumplist {
    /// Call *before* performing a recorded jump, with the current view.
    /// Drops any forward history (like a browser).
    pub fn record(&mut self, here: Mark) {
        self.entries.truncate(self.pos);
        self.push(here);
        self.pos = self.entries.len();
    }

    /// Go back `n` entries from `here`. `None` if there is nowhere to go.
    pub fn back(&mut self, here: Mark, n: usize) -> Option<Mark> {
        let cur = if self.pos >= self.entries.len() {
            // At the tip: remember where we are so Ctrl-I can come back.
            self.push(here);
            self.entries.len() - 1
        } else {
            self.entries[self.pos] = here;
            self.pos
        };
        if cur == 0 {
            self.pos = cur;
            return None;
        }
        self.pos = cur.saturating_sub(n.max(1));
        Some(self.entries[self.pos])
    }

    /// Go forward `n` entries from `here`. `None` at the newest entry.
    pub fn forward(&mut self, here: Mark, n: usize) -> Option<Mark> {
        if self.pos + 1 >= self.entries.len() {
            return None;
        }
        self.entries[self.pos] = here;
        self.pos = (self.pos + n.max(1)).min(self.entries.len() - 1);
        Some(self.entries[self.pos])
    }

    fn push(&mut self, m: Mark) {
        if self.entries.last() != Some(&m) {
            self.entries.push(m);
            if self.entries.len() > CAP {
                self.entries.remove(0);
            }
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::Fit;

    fn m(page: usize) -> Mark {
        Mark {
            page,
            cx: 0.5,
            cy: 0.0,
            zoom: 1.0,
            fit: Fit::Page,
        }
    }

    #[test]
    fn back_and_forward_round_trip() {
        let mut j = Jumplist::default();
        // At page 0, jump to 5; at 5, jump to 9.
        j.record(m(0));
        j.record(m(5));
        assert_eq!(j.back(m(9), 1), Some(m(5)));
        assert_eq!(j.back(m(5), 1), Some(m(0)));
        assert_eq!(j.back(m(0), 1), None, "start of list");
        assert_eq!(j.forward(m(0), 1), Some(m(5)));
        assert_eq!(j.forward(m(5), 1), Some(m(9)), "tip position was saved");
        assert_eq!(j.forward(m(9), 1), None, "end of list");
    }

    #[test]
    fn empty_list_goes_nowhere() {
        let mut j = Jumplist::default();
        assert_eq!(j.back(m(3), 1), None);
        assert_eq!(j.forward(m(3), 1), None);
    }

    #[test]
    fn counts_jump_several_and_clamp() {
        let mut j = Jumplist::default();
        for p in 0..5 {
            j.record(m(p));
        }
        assert_eq!(j.back(m(5), 3), Some(m(2)));
        assert_eq!(j.back(m(2), 10), Some(m(0)));
        assert_eq!(j.forward(m(0), 99), Some(m(5)));
    }

    #[test]
    fn new_jump_from_middle_truncates_forward_history() {
        let mut j = Jumplist::default();
        j.record(m(0));
        j.record(m(5));
        assert_eq!(j.back(m(9), 1), Some(m(5)));
        // At 5, jump somewhere new: 9 is forgotten.
        j.record(m(5));
        assert_eq!(j.forward(m(7), 1), None);
        assert_eq!(j.back(m(7), 1), Some(m(5)));
        assert_eq!(j.back(m(5), 1), Some(m(0)));
    }

    #[test]
    fn position_changes_while_back_are_remembered() {
        let mut j = Jumplist::default();
        j.record(m(0));
        assert_eq!(j.back(m(4), 1), Some(m(0)));
        let mut panned = m(0);
        panned.cy = 0.8;
        assert_eq!(j.forward(panned, 1), Some(m(4)));
        assert_eq!(j.back(m(4), 1), Some(panned));
    }

    #[test]
    fn dedupes_and_caps() {
        let mut j = Jumplist::default();
        j.record(m(1));
        j.record(m(1));
        assert_eq!(j.len(), 1);
        for p in 0..(CAP + 20) {
            j.record(m(p));
        }
        assert_eq!(j.len(), CAP);
        // Oldest dropped. Going back from the tip saves the tip (one more
        // entry, dropping another), leaving CAP - 1 steps back.
        let mut steps = 0;
        let mut here = m(999);
        while let Some(prev) = j.back(here, 1) {
            here = prev;
            steps += 1;
        }
        assert_eq!(steps, CAP - 1);
        assert_eq!(here, m(21));
    }
}
