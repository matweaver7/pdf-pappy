//! View state (page, zoom, fit, pan) and pure layout maths.
//!
//! Everything here is terminal- and backend-agnostic so it can be tested.

use crate::nav::Dest;
use crate::pdf::{PageSize, PxRect};

/// Pane geometry. Cell sizes are in *device* pixels (HiDPI already applied).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geometry {
    pub cols: u16,
    pub rows: u16,
    pub cell_w: f64,
    pub cell_h: f64,
    /// 1 when the status bar is shown, 0 in full-screen mode.
    pub status_rows: u16,
}

impl Geometry {
    /// Rows available for the image (everything but the status bar).
    pub fn image_rows(&self) -> u16 {
        self.rows.saturating_sub(self.status_rows).max(1)
    }
}

/// Content box as fractions of the page: (x0, y0, x1, y1), each in [0, 1].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CropBox {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl CropBox {
    pub const FULL: CropBox = CropBox {
        x0: 0.0,
        y0: 0.0,
        x1: 1.0,
        y1: 1.0,
    };

    /// The same box after rotating the page `q` quarter turns clockwise.
    pub fn rotated(self, q: u8) -> CropBox {
        let CropBox { x0, y0, x1, y1 } = self;
        match q % 4 {
            1 => CropBox {
                x0: 1.0 - y1,
                y0: x0,
                x1: 1.0 - y0,
                y1: x1,
            },
            2 => CropBox {
                x0: 1.0 - x1,
                y0: 1.0 - y1,
                x1: 1.0 - x0,
                y1: 1.0 - y0,
            },
            3 => CropBox {
                x0: y0,
                y0: 1.0 - x1,
                x1: y1,
                y1: 1.0 - x0,
            },
            _ => self,
        }
    }
}

/// Map a window in the rotated page (rotated `q` quarter turns clockwise) back
/// to the unrotated page, which is what the rasterizer renders. `wu`/`hu` are
/// the unrotated page dimensions in pixels.
pub fn unrotate_window(r: PxRect, q: u8, wu: u32, hu: u32) -> PxRect {
    let PxRect { x, y, w, h } = r;
    match q % 4 {
        1 => PxRect {
            x: y,
            y: hu.saturating_sub(x + w),
            w: h,
            h: w,
        },
        2 => PxRect {
            x: wu.saturating_sub(x + w),
            y: hu.saturating_sub(y + h),
            w,
            h,
        },
        3 => PxRect {
            x: wu.saturating_sub(y + h),
            y: x,
            w: h,
            h: w,
        },
        _ => r,
    }
}

/// Direction of a `hjkl` / arrow-key scroll.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Page,
    Width,
}

/// A remembered position for the jumplist. Display toggles (rotation, crop,
/// invert) are deliberately not part of it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mark {
    pub page: usize,
    pub cx: f64,
    pub cy: f64,
    pub zoom: f64,
    pub fit: Fit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct View {
    /// 0-based page index.
    pub page: usize,
    pub fit: Fit,
    /// Multiplier on top of the fit scale. 1.0 = exactly fitted.
    pub zoom: f64,
    /// Viewport centre as a fraction of the content box.
    pub cx: f64,
    pub cy: f64,
    pub crop: bool,
    pub invert: bool,
    /// Quarter turns clockwise (0–3).
    pub rotation: u8,
    /// When set, replaces the fit scale with `dpi / 72`.
    pub fixed_dpi: Option<f64>,
}

pub const ZOOM_STEP: f64 = 1.25;
pub const ZOOM_MIN: f64 = 0.1;
pub const ZOOM_MAX: f64 = 16.0;

/// Everything needed to render and place one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub dpi: f64,
    /// Region of the full page (rendered at `dpi`) to rasterize.
    pub window: PxRect,
    /// Placement in cells, relative to the pane's top-left.
    pub col0: u16,
    pub row0: u16,
    pub img_cols: u16,
    pub img_rows: u16,
    /// Content (cropped page) size in pixels at `dpi`.
    pub content_w: f64,
    pub content_h: f64,
    /// Visible part of the content in pixels.
    pub view_w: f64,
    pub view_h: f64,
    /// Top-left of the visible part, in content pixels.
    pub ox: f64,
    pub oy: f64,
}

impl View {
    pub fn new(page: usize) -> Self {
        View {
            page,
            fit: Fit::Page,
            zoom: 1.0,
            cx: 0.5,
            cy: 0.0,
            crop: false,
            invert: false,
            rotation: 0,
            fixed_dpi: None,
        }
    }

    pub fn layout(&self, unrotated: PageSize, crop: CropBox, g: Geometry) -> Layout {
        // All layout maths happen in the rotated (displayed) orientation; only
        // the final window is mapped back for the rasterizer.
        let q = self.rotation % 4;
        let page = if q % 2 == 1 {
            PageSize {
                w: unrotated.h,
                h: unrotated.w,
            }
        } else {
            unrotated
        };
        let crop = if self.crop {
            crop.rotated(q)
        } else {
            CropBox::FULL
        };
        let cw_pt = (page.w * (crop.x1 - crop.x0)).max(1.0);
        let ch_pt = (page.h * (crop.y1 - crop.y0)).max(1.0);
        let vp_w = g.cols as f64 * g.cell_w;
        let vp_h = g.image_rows() as f64 * g.cell_h;

        let fit = match (self.fixed_dpi, self.fit) {
            (Some(dpi), _) => dpi / 72.0,
            (None, Fit::Page) => (vp_w / cw_pt).min(vp_h / ch_pt),
            (None, Fit::Width) => vp_w / cw_pt,
        };
        let scale = fit * self.zoom; // device px per pt
        let content_w = cw_pt * scale;
        let content_h = ch_pt * scale;
        let view_w = content_w.min(vp_w);
        let view_h = content_h.min(vp_h);

        let (cx, cy) = clamp_centre(self.cx, self.cy, content_w, content_h, view_w, view_h);
        let ox = cx * content_w - view_w / 2.0;
        let oy = cy * content_h - view_h / 2.0;

        let window_r = PxRect {
            x: (crop.x0 * page.w * scale + ox).round().max(0.0) as u32,
            y: (crop.y0 * page.h * scale + oy).round().max(0.0) as u32,
            w: view_w.round().max(1.0) as u32,
            h: view_h.round().max(1.0) as u32,
        };
        let window = unrotate_window(
            window_r,
            q,
            (unrotated.w * scale).round() as u32,
            (unrotated.h * scale).round() as u32,
        );

        let img_cols = ((view_w / g.cell_w).round() as u16).clamp(1, g.cols.max(1));
        let img_rows = ((view_h / g.cell_h).round() as u16).clamp(1, g.image_rows());
        Layout {
            dpi: 72.0 * scale,
            window,
            col0: (g.cols - img_cols) / 2,
            row0: (g.image_rows() - img_rows) / 2,
            img_cols,
            img_rows,
            content_w,
            content_h,
            view_w,
            view_h,
            ox,
            oy,
        }
    }

    /// Pan by a fraction of the visible viewport. Clamped so it never drifts
    /// past the content edges.
    pub fn pan(&mut self, dx: f64, dy: f64, l: &Layout) {
        // Start from the clamped centre: after landing at the bottom of a page
        // `cy` is 1.0, which the layout shows as the bottom edge.
        let (cx, cy) = self.clamped_centre(l);
        let cx = cx + dx * l.view_w / l.content_w;
        let cy = cy + dy * l.view_h / l.content_h;
        (self.cx, self.cy) = clamp_centre(cx, cy, l.content_w, l.content_h, l.view_w, l.view_h);
    }

    fn clamped_centre(&self, l: &Layout) -> (f64, f64) {
        clamp_centre(
            self.cx,
            self.cy,
            l.content_w,
            l.content_h,
            l.view_w,
            l.view_h,
        )
    }

    /// `hjkl`: pan `step` (a fraction of the viewport, count applied) in `dir`
    /// when the content overflows the pane that way, otherwise flip `n` pages.
    ///
    /// Vertically, a press at the bottom edge goes to the top of the next page
    /// and a press at the top edge to the bottom of the previous one; a pan
    /// that would overshoot stops at the edge first. Horizontally, panning
    /// stops at the edges.
    pub fn scroll(&mut self, dir: Dir, step: f64, n: usize, l: &Layout, n_pages: usize) {
        // Sub-pixel slack so rounding never makes a fitted page "pannable".
        const EPS: f64 = 1e-6;
        let (_, cy) = self.clamped_centre(l);
        match dir {
            Dir::Left | Dir::Right if l.content_w <= l.view_w + 0.5 => {
                self.flip(dir == Dir::Right, n, n_pages)
            }
            Dir::Left => self.pan(-step, 0.0, l),
            Dir::Right => self.pan(step, 0.0, l),
            Dir::Up | Dir::Down if l.content_h <= l.view_h + 0.5 => {
                self.flip(dir == Dir::Down, n, n_pages)
            }
            Dir::Down => {
                let bottom = 1.0 - l.view_h / 2.0 / l.content_h;
                if cy >= bottom - EPS {
                    self.goto(self.page.saturating_add(1), n_pages);
                } else {
                    self.pan(0.0, step, l);
                }
            }
            Dir::Up => {
                let top = l.view_h / 2.0 / l.content_h;
                if cy <= top + EPS {
                    if self.page > 0 {
                        self.goto(self.page - 1, n_pages);
                        self.cy = 1.0; // clamped to the bottom edge by the layout
                    }
                } else {
                    self.pan(0.0, -step, l);
                }
            }
        }
    }

    /// Flip `n` pages forward or back, landing at the top.
    pub fn flip(&mut self, forward: bool, n: usize, n_pages: usize) {
        let p = if forward {
            self.page.saturating_add(n)
        } else {
            self.page.saturating_sub(n)
        };
        self.goto(p, n_pages);
    }

    /// Jump to `page` (0-based), clamped. New pages start at the top.
    pub fn goto(&mut self, page: usize, n_pages: usize) {
        let p = page.min(n_pages.saturating_sub(1));
        if p != self.page {
            self.page = p;
            self.cy = 0.0;
        }
    }

    /// Jump so `dest` sits at the top of the viewport. `page` is the target
    /// page's size (with `/Rotate` applied, like `layout` takes) and `crop` its
    /// crop box. Zoom, fit and display toggles are kept.
    pub fn goto_dest(
        &mut self,
        dest: &Dest,
        n_pages: usize,
        page: PageSize,
        crop: CropBox,
        g: Geometry,
    ) {
        self.goto(dest.page, n_pages);
        let l = self.layout(page, crop, g);
        let (tx, ty) = self.content_point(page, crop, dest.x, dest.y);
        let half_h = l.view_h / 2.0 / l.content_h;
        let half_w = l.view_w / 2.0 / l.content_w;
        let cy = match ty {
            Some(ty) => ty + half_h,
            None => 0.0,
        };
        let cx = match tx {
            // Only move sideways if the target is out of view: then put it at the left edge.
            Some(tx) if tx < self.cx - half_w || tx > self.cx + half_w => tx + half_w,
            _ => self.cx,
        };
        (self.cx, self.cy) = clamp_centre(cx, cy, l.content_w, l.content_h, l.view_w, l.view_h);
    }

    /// A page point (top-down points, `/Rotate` applied) as fractions of the
    /// displayed content box: viewer rotation and crop applied. Unknown
    /// coordinates stay unknown.
    pub fn content_point(
        &self,
        page: PageSize,
        crop: CropBox,
        x: Option<f64>,
        y: Option<f64>,
    ) -> (Option<f64>, Option<f64>) {
        let fx = x.map(|x| x / page.w.max(1.0));
        let fy = y.map(|y| y / page.h.max(1.0));
        let q = self.rotation % 4;
        let (fx, fy) = match q {
            1 => (fy.map(|f| 1.0 - f), fx),
            2 => (fx.map(|f| 1.0 - f), fy.map(|f| 1.0 - f)),
            3 => (fy, fx.map(|f| 1.0 - f)),
            _ => (fx, fy),
        };
        let c = if self.crop {
            crop.rotated(q)
        } else {
            CropBox::FULL
        };
        (
            fx.map(|f| (f - c.x0) / (c.x1 - c.x0).max(1e-9)),
            fy.map(|f| (f - c.y0) / (c.y1 - c.y0).max(1e-9)),
        )
    }

    /// The part of the view a jumplist entry remembers.
    pub fn mark(&self) -> Mark {
        Mark {
            page: self.page,
            cx: self.cx,
            cy: self.cy,
            zoom: self.zoom,
            fit: self.fit,
        }
    }

    /// Restore a jumplist entry; the page is clamped if the document shrank.
    pub fn restore(&mut self, m: &Mark, n_pages: usize) {
        self.page = m.page.min(n_pages.saturating_sub(1));
        self.cx = m.cx;
        self.cy = m.cy;
        self.zoom = m.zoom;
        self.fit = m.fit;
    }

    /// After a reload the document may be shorter: clamp without resetting pan.
    pub fn clamp_page(&mut self, n_pages: usize) {
        self.page = self.page.min(n_pages.saturating_sub(1));
    }

    pub fn zoom_by(&mut self, factor: f64) {
        self.zoom = (self.zoom * factor).clamp(ZOOM_MIN, ZOOM_MAX);
    }

    pub fn rotate(&mut self) {
        self.rotation = (self.rotation + 1) % 4;
        self.cx = 0.5;
        self.cy = 0.0;
    }

    pub fn set_fit(&mut self, fit: Fit) {
        self.fit = fit;
        self.zoom = 1.0;
        self.cx = 0.5;
        self.cy = 0.0;
    }
}

fn clamp_centre(cx: f64, cy: f64, cw: f64, ch: f64, vw: f64, vh: f64) -> (f64, f64) {
    let clamp1 = |c: f64, content: f64, view: f64| {
        if view >= content {
            0.5
        } else {
            let half = view / 2.0 / content;
            c.clamp(half, 1.0 - half)
        }
    };
    (clamp1(cx, cw, vw), clamp1(cy, ch, vh))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LETTER: PageSize = PageSize { w: 612.0, h: 792.0 };
    // 80x41 pane (40 image rows), 10x20 px cells → 800x800 px viewport.
    const G: Geometry = Geometry {
        cols: 80,
        rows: 41,
        cell_w: 10.0,
        cell_h: 20.0,
        status_rows: 1,
    };

    #[test]
    fn fit_page_is_height_bound_and_centred() {
        let v = View::new(0);
        let l = v.layout(LETTER, CropBox::FULL, G);
        assert!((l.view_h - 800.0).abs() < 1e-6);
        assert!((l.view_w - 800.0 * 612.0 / 792.0).abs() < 1e-6);
        assert_eq!(l.img_rows, 40);
        assert_eq!(l.img_cols, 62); // 618.18/10
        assert_eq!(l.col0, 9);
        assert_eq!(l.row0, 0);
        assert_eq!((l.window.x, l.window.y), (0, 0));
        assert!((l.dpi - 72.0 * 800.0 / 792.0).abs() < 1e-6);
    }

    #[test]
    fn fit_width_overflows_vertically_and_starts_at_top() {
        let mut v = View::new(0);
        v.set_fit(Fit::Width);
        let l = v.layout(LETTER, CropBox::FULL, G);
        assert_eq!(l.img_cols, 80);
        assert_eq!(l.img_rows, 40);
        assert!(l.content_h > 800.0);
        assert_eq!(l.window.y, 0);
        assert_eq!(l.window.h, 800);
    }

    fn lay(v: &View) -> Layout {
        v.layout(LETTER, CropBox::FULL, G)
    }

    /// Scroll once in `dir` with the default 10% step.
    fn scroll(v: &mut View, dir: Dir, n: usize) {
        let l = lay(v);
        v.scroll(dir, 0.1 * n as f64, n, &l, 10);
    }

    fn at_bottom(v: &View) -> bool {
        let l = lay(v);
        (l.window.y + l.window.h) as f64 >= l.content_h - 1.0
    }

    #[test]
    fn scroll_flips_when_page_fits() {
        let mut v = View::new(4); // fit page: no overflow either way
        scroll(&mut v, Dir::Down, 1);
        assert_eq!(v.page, 5);
        scroll(&mut v, Dir::Right, 3);
        assert_eq!(v.page, 8);
        scroll(&mut v, Dir::Up, 1);
        assert_eq!(v.page, 7);
        scroll(&mut v, Dir::Left, 2);
        assert_eq!(v.page, 5);
    }

    #[test]
    fn scroll_sideways_flips_in_fill_width() {
        let mut v = View::new(2);
        v.set_fit(Fit::Width);
        scroll(&mut v, Dir::Down, 1);
        scroll(&mut v, Dir::Right, 1);
        assert_eq!((v.page, v.cy), (3, 0.0), "next page, at the top");
        scroll(&mut v, Dir::Left, 1);
        assert_eq!(v.page, 2);
    }

    #[test]
    fn scroll_down_pans_to_bottom_then_next_page() {
        let mut v = View::new(2);
        v.set_fit(Fit::Width);
        let mut presses = 0;
        while !at_bottom(&v) {
            scroll(&mut v, Dir::Down, 1);
            assert_eq!(v.page, 2, "no flip while there is page left");
            presses += 1;
            assert!(presses < 100);
        }
        assert!(presses > 1);
        scroll(&mut v, Dir::Down, 1);
        assert_eq!(v.page, 3);
        assert_eq!(lay(&v).window.y, 0, "lands at the top");
    }

    #[test]
    fn scroll_overshoot_stops_at_edge() {
        let mut v = View::new(2);
        v.set_fit(Fit::Width);
        scroll(&mut v, Dir::Down, 50); // 5 viewports: far past the bottom
        assert_eq!(v.page, 2);
        assert!(at_bottom(&v));
    }

    #[test]
    fn scroll_up_at_top_lands_at_bottom_of_previous() {
        let mut v = View::new(3);
        v.set_fit(Fit::Width);
        scroll(&mut v, Dir::Up, 1);
        assert_eq!(v.page, 2);
        assert!(at_bottom(&v));
        // The next press scrolls up straight away.
        let y = lay(&v).window.y;
        scroll(&mut v, Dir::Up, 1);
        assert_eq!(v.page, 2);
        assert!(lay(&v).window.y < y);
    }

    #[test]
    fn scroll_stops_at_first_and_last_page() {
        let mut v = View::new(0);
        v.set_fit(Fit::Width);
        scroll(&mut v, Dir::Up, 1);
        assert_eq!((v.page, v.cy), (0, 0.0));
        let mut v = View::new(9);
        v.set_fit(Fit::Width);
        scroll(&mut v, Dir::Down, 50);
        scroll(&mut v, Dir::Down, 1);
        assert_eq!(v.page, 9);
        assert!(at_bottom(&v));
    }

    #[test]
    fn scroll_sideways_stops_at_edges_when_zoomed() {
        let mut v = View::new(2);
        v.set_fit(Fit::Width);
        v.zoom_by(2.0);
        for _ in 0..50 {
            scroll(&mut v, Dir::Right, 1);
        }
        assert_eq!(v.page, 2);
        let l = lay(&v);
        assert!((l.window.x + l.window.w) as f64 >= l.content_w - 1.0);
        for _ in 0..50 {
            scroll(&mut v, Dir::Left, 1);
        }
        assert_eq!((v.page, lay(&v).window.x), (2, 0));
    }

    #[test]
    fn flip_keeps_sideways_position() {
        let mut v = View::new(2);
        v.set_fit(Fit::Width);
        v.zoom_by(2.0);
        scroll(&mut v, Dir::Right, 3);
        scroll(&mut v, Dir::Down, 3);
        let cx = v.cx;
        v.flip(false, 1, 10);
        assert_eq!((v.page, v.cx, v.cy), (1, cx, 0.0));
    }

    #[test]
    fn pan_clamps_at_bottom_edge() {
        let mut v = View::new(0);
        v.set_fit(Fit::Width);
        let l = v.layout(LETTER, CropBox::FULL, G);
        for _ in 0..100 {
            v.pan(0.0, 1.0, &l);
        }
        let l2 = v.layout(LETTER, CropBox::FULL, G);
        let bottom = l2.window.y + l2.window.h;
        assert!((bottom as f64 - l2.content_h).abs() <= 1.0);
        // one step back up moves immediately (no accumulated overshoot)
        v.pan(0.0, -1.0 / 3.0, &l2);
        let l3 = v.layout(LETTER, CropBox::FULL, G);
        assert!(l3.window.y < l2.window.y);
    }

    #[test]
    fn zoom_rasterizes_at_higher_dpi_with_window() {
        let mut v = View::new(0);
        let base = v.layout(LETTER, CropBox::FULL, G).dpi;
        v.zoom_by(2.0);
        let l = v.layout(LETTER, CropBox::FULL, G);
        assert!((l.dpi - base * 2.0).abs() < 1e-6);
        assert!(l.window.w <= 800 && l.window.h <= 800);
        assert!(l.window.x > 0, "horizontally centred window");
    }

    #[test]
    fn crop_offsets_window_into_page() {
        let mut v = View::new(0);
        v.crop = true;
        let c = CropBox {
            x0: 0.1,
            y0: 0.1,
            x1: 0.9,
            y1: 0.9,
        };
        let l = v.layout(LETTER, c, G);
        let scale = l.dpi / 72.0;
        assert_eq!(l.window.x, (0.1 * 612.0 * scale).round() as u32);
        assert_eq!(l.window.y, (0.1 * 792.0 * scale).round() as u32);
    }

    #[test]
    fn reload_clamp_keeps_pan_goto_resets() {
        let mut v = View::new(9);
        v.cy = 0.7;
        v.clamp_page(5);
        assert_eq!(v.page, 4);
        assert_eq!(v.cy, 0.7);
        v.goto(2, 5);
        assert_eq!((v.page, v.cy), (2, 0.0));
        v.goto(99, 5);
        assert_eq!(v.page, 4);
    }

    #[test]
    fn tiny_pane_never_underflows() {
        let g = Geometry {
            cols: 1,
            rows: 1,
            cell_w: 10.0,
            cell_h: 20.0,
            status_rows: 1,
        };
        let l = View::new(0).layout(LETTER, CropBox::FULL, g);
        assert_eq!((l.img_cols, l.img_rows, l.col0, l.row0), (1, 1, 0, 0));
    }

    #[test]
    fn fullscreen_uses_all_rows() {
        let g = Geometry {
            status_rows: 0,
            ..G
        };
        assert_eq!(g.image_rows(), 41);
        assert_eq!(G.image_rows(), 40);
    }

    #[test]
    fn rotation_swaps_aspect() {
        let mut v = View::new(0);
        v.rotate();
        let l = v.layout(LETTER, CropBox::FULL, G);
        // landscape now: width-bound in an 800x800 viewport
        assert!((l.view_w - 800.0).abs() < 1e-6);
        assert!(l.view_h < 800.0);
        // the unrotated render window is portrait-shaped
        assert!(l.window.h > l.window.w);
    }

    #[test]
    fn unrotate_window_maps_corners() {
        // Unrotated page 100x200 px. Rotated 90° cw it is 200x100.
        // Rotated top-left 10x20 window at (0,0) is the unrotated bottom-left.
        let r = PxRect {
            x: 0,
            y: 0,
            w: 10,
            h: 20,
        };
        assert_eq!(
            unrotate_window(r, 1, 100, 200),
            PxRect {
                x: 0,
                y: 190,
                w: 20,
                h: 10
            }
        );
        assert_eq!(
            unrotate_window(r, 2, 100, 200),
            PxRect {
                x: 90,
                y: 180,
                w: 10,
                h: 20
            }
        );
        assert_eq!(
            unrotate_window(r, 3, 100, 200),
            PxRect {
                x: 80,
                y: 0,
                w: 20,
                h: 10
            }
        );
        assert_eq!(unrotate_window(r, 0, 100, 200), r);
    }

    #[test]
    fn crop_box_rotation_round_trips() {
        let c = CropBox {
            x0: 0.1,
            y0: 0.2,
            x1: 0.7,
            y1: 0.9,
        };
        let r = c.rotated(1).rotated(1).rotated(1).rotated(1);
        for (a, b) in [(c.x0, r.x0), (c.y0, r.y0), (c.x1, r.x1), (c.y1, r.y1)] {
            assert!((a - b).abs() < 1e-12);
        }
        let r1 = c.rotated(1);
        assert!((r1.x0 - 0.1).abs() < 1e-12 && (r1.y0 - 0.1).abs() < 1e-12);
    }

    fn top_y_pt(v: &View, page: PageSize, g: Geometry) -> f64 {
        // Page y (points) shown at the top edge of the viewport, rotation 0, no crop.
        let l = v.layout(page, CropBox::FULL, g);
        let oy = v.cy * l.content_h - l.view_h / 2.0;
        oy / l.content_h * page.h
    }

    #[test]
    fn goto_dest_puts_target_at_top_in_fill_width() {
        let mut v = View::new(0);
        v.set_fit(Fit::Width);
        let d = Dest {
            page: 2,
            x: Some(100.0),
            y: Some(150.0),
        };
        v.goto_dest(&d, 5, LETTER, CropBox::FULL, G);
        assert_eq!(v.page, 2);
        assert!((top_y_pt(&v, LETTER, G) - 150.0).abs() < 1e-6);
        assert_eq!(v.cx, 0.5, "x visible: no horizontal move");
    }

    #[test]
    fn goto_dest_zoomed_and_clamped_at_bottom() {
        let mut v = View::new(0);
        v.zoom_by(3.0);
        let d = Dest {
            page: 0,
            x: None,
            y: Some(200.0),
        };
        v.goto_dest(&d, 1, LETTER, CropBox::FULL, G);
        assert!((top_y_pt(&v, LETTER, G) - 200.0).abs() < 1e-6);
        // Near the bottom the page stops at its edge instead.
        let d = Dest {
            page: 0,
            x: None,
            y: Some(790.0),
        };
        v.goto_dest(&d, 1, LETTER, CropBox::FULL, G);
        let l = v.layout(LETTER, CropBox::FULL, G);
        assert!((l.window.y + l.window.h) as f64 >= l.content_h - 1.0);
        // y = None → top of page.
        v.goto_dest(
            &Dest {
                page: 0,
                x: None,
                y: None,
            },
            1,
            LETTER,
            CropBox::FULL,
            G,
        );
        assert_eq!(v.layout(LETTER, CropBox::FULL, G).window.y, 0);
    }

    #[test]
    fn goto_dest_moves_sideways_only_when_off_screen() {
        let mut v = View::new(0);
        v.zoom_by(4.0);
        v.goto_dest(
            &Dest {
                page: 0,
                x: Some(10.0),
                y: Some(100.0),
            },
            1,
            LETTER,
            CropBox::FULL,
            G,
        );
        let l = v.layout(LETTER, CropBox::FULL, G);
        let scale = l.dpi / 72.0;
        assert_eq!(
            l.window.x,
            (10.0 * scale).round() as u32,
            "target at the left edge"
        );
    }

    #[test]
    fn content_point_handles_rotation_and_crop() {
        let mut v = View::new(0);
        assert_eq!(
            v.content_point(LETTER, CropBox::FULL, Some(0.0), Some(792.0)),
            (Some(0.0), Some(1.0))
        );
        v.rotate(); // 90° cw: page top-left → display top-right
        assert_eq!(
            v.content_point(LETTER, CropBox::FULL, Some(0.0), Some(0.0)),
            (Some(1.0), Some(0.0))
        );
        assert_eq!(
            v.content_point(LETTER, CropBox::FULL, None, Some(0.0)),
            (Some(1.0), None)
        );
        let mut v = View::new(0);
        v.crop = true;
        let c = CropBox {
            x0: 0.0,
            y0: 0.5,
            x1: 1.0,
            y1: 1.0,
        };
        assert_eq!(v.content_point(LETTER, c, None, Some(594.0)).1, Some(0.5));
    }

    #[test]
    fn mark_restore_round_trip() {
        let mut v = View::new(3);
        v.set_fit(Fit::Width);
        v.zoom_by(2.0);
        v.cy = 0.4;
        let m = v.mark();
        let mut w = View::new(0);
        w.restore(&m, 10);
        assert_eq!(w.mark(), m);
        w.restore(&m, 2);
        assert_eq!(w.page, 1);
    }
}
