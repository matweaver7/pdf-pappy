//! Main loop and state machine.
//!
//! Invariant: whatever is on screen stays there until its replacement is fully
//! rendered. Nothing ever clears the image except a geometry change.

use crate::graphics::Encoder;
use crate::keys::{Action, Edge, HELP, Key, Parser};
use crate::pdf::Rasterizer;
use crate::render::{Done, FrameKey, Job, Pool};
use crate::term::{self, CellOverride};
use crate::view::{CropBox, Fit, Geometry, Layout, View};
use crate::watch::{DocEvent, Document, Loader};
use anyhow::Result;
use crossterm::event::{self, Event};
use lru::LruCache;
use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

pub struct Config {
    pub file_name: String,
    pub encoder: Encoder,
    pub cells: CellOverride,
    pub warning: Option<&'static str>,
    pub pan_step: f64,
}

struct Shown {
    key: FrameKey,
    layout: Layout,
}

enum Msg {
    Flash(String, Instant),
    Sticky(String),
}

pub struct App {
    cfg: Config,
    doc: Document,
    view: View,
    parser: Parser,
    geom: Geometry,
    pool: Pool,
    done_rx: Receiver<Done>,
    doc_rx: Receiver<DocEvent>,
    loader: Loader,
    cache: LruCache<FrameKey, Arc<Vec<u8>>>,
    crops: HashMap<(u64, usize), CropBox>,
    shown: Option<Shown>,
    need_clear: bool,
    dirty: bool,
    status_cache: String,
    msg: Option<Msg>,
    show_status: bool,
    help: bool,
    quit: Arc<AtomicBool>,
}

const FLASH: Duration = Duration::from_millis(1500);

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: Config,
        doc: Document,
        view: View,
        raster: Arc<dyn Rasterizer>,
        loader: Loader,
        doc_rx: Receiver<DocEvent>,
        quit: Arc<AtomicBool>,
    ) -> Result<App> {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let pool = Pool::new(2, raster, done_tx);
        let geom = term::geometry(cfg.cells, true)?;
        let parser = Parser::new(cfg.pan_step);
        let msg = cfg.warning.map(|w| Msg::Sticky(w.to_string()));
        Ok(App {
            cfg,
            doc,
            view,
            parser,
            geom,
            pool,
            done_rx,
            doc_rx,
            loader,
            cache: LruCache::new(NonZeroUsize::new(16).expect("nonzero")),
            crops: HashMap::new(),
            shown: None,
            need_clear: true,
            dirty: true,
            status_cache: String::new(),
            msg,
            show_status: true,
            help: false,
            quit,
        })
    }

    pub fn run(&mut self) -> Result<()> {
        let mut out = BufWriter::with_capacity(1 << 20, std::io::stdout());
        while !self.quit.load(Ordering::Relaxed) {
            if self.dirty {
                self.dirty = false;
                self.schedule();
            }
            self.present(&mut out)?;

            if event::poll(Duration::from_millis(15))? {
                // Drain everything that's queued so key repeat doesn't lag.
                loop {
                    self.on_event(event::read()?);
                    if !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
            }
            while let Ok(done) = self.done_rx.try_recv() {
                self.on_done(done);
            }
            while let Ok(ev) = self.doc_rx.try_recv() {
                self.on_doc(ev);
            }
            if let Some(Msg::Flash(_, t)) = &self.msg
                && t.elapsed() > FLASH
            {
                self.msg = self.cfg.warning.map(|w| Msg::Sticky(w.to_string()));
            }
        }
        Ok(())
    }

    // ---- state ---------------------------------------------------------

    fn crop_for(&self, page: usize) -> Option<CropBox> {
        if !self.view.crop {
            return Some(CropBox::FULL);
        }
        self.crops.get(&(self.doc.generation, page)).copied()
    }

    /// Layout + key for `view` (which may differ from self.view for prefetch).
    fn target(&self, view: &View) -> Option<(FrameKey, Layout)> {
        let crop = self.crop_for(view.page)?;
        let l = view.layout(self.doc.pages[view.page], crop, self.geom);
        let key = FrameKey::new(
            self.doc.generation,
            view.page,
            l.dpi,
            l.window,
            view.invert,
            view.rotation,
        );
        Some((key, l))
    }

    /// Build the job list: current page first, then neighbours.
    fn schedule(&mut self) {
        let n = self.doc.pages.len();
        let mut views = vec![self.view.clone()];
        for p in [self.view.page + 1, self.view.page.wrapping_sub(1)] {
            if p < n {
                let mut v = self.view.clone();
                v.goto(p, n);
                views.push(v);
            }
        }
        let mut jobs = Vec::new();
        for v in &views {
            match self.target(v) {
                Some((key, _)) if self.cache.contains(&key) => {}
                Some((key, _)) => jobs.push(Job::Frame {
                    key,
                    path: self.doc.snapshot.clone(),
                }),
                None => jobs.push(Job::Crop {
                    generation: self.doc.generation,
                    page: v.page,
                    path: self.doc.snapshot.clone(),
                }),
            }
        }
        self.pool.set_jobs(jobs);
    }

    fn apply(&mut self, a: Action) {
        let n = self.doc.pages.len();
        let page = self.view.page;
        match a {
            Action::Next(k) => self.view.goto(page.saturating_add(k), n),
            Action::Prev(k) => self.view.goto(page.saturating_sub(k), n),
            Action::Goto(p) => self.view.goto(p.saturating_sub(1), n),
            Action::Pan { dx, dy } => self.pan(dx, dy),
            Action::Edge(e) => {
                const FAR: f64 = 1e9; // clamped to the page edge by `pan`
                match e {
                    Edge::Top => self.pan(0.0, -FAR),
                    Edge::Bottom => self.pan(0.0, FAR),
                    Edge::Left => self.pan(-FAR, 0.0),
                    Edge::Right => self.pan(FAR, 0.0),
                }
            }
            Action::Zoom(f) => self.view.zoom_by(f),
            Action::ToggleFill => self.view.set_fit(match self.view.fit {
                Fit::Page => Fit::Width,
                Fit::Width => Fit::Page,
            }),
            Action::ToggleCrop => self.view.crop = !self.view.crop,
            Action::ToggleInvert => self.view.invert = !self.view.invert,
            Action::ToggleStatus => {
                self.show_status = !self.show_status;
                self.refresh_geometry();
                self.redraw_all();
            }
            Action::Rotate => self.view.rotate(),
            Action::Reload => {
                self.loader.reload();
                self.msg = Some(Msg::Flash("reloading…".into(), Instant::now()));
            }
            Action::Redraw => self.redraw_all(),
            Action::Help => {
                self.help = true;
                self.redraw_all();
            }
            Action::Suspend => {
                let _ = term::suspend();
                self.refresh_geometry();
                self.redraw_all();
            }
            Action::NotYet(m) => self.msg = Some(Msg::Flash(m.into(), Instant::now())),
            Action::Quit => self.quit.store(true, Ordering::Relaxed),
        }
        self.dirty = true;
    }

    fn pan(&mut self, dx: f64, dy: f64) {
        if let Some((_, l)) = self.target(&self.view) {
            self.view.pan(dx, dy, &l);
        }
    }

    fn refresh_geometry(&mut self) {
        if let Ok(g) = term::geometry(self.cfg.cells, self.show_status) {
            self.geom = g;
        }
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Key(k) => {
                if let Some(key) = Key::from_event(k) {
                    if self.help {
                        // Any key closes the help overlay.
                        self.help = false;
                        self.redraw_all();
                    } else if let Some(a) = self.parser.feed(key) {
                        self.apply(a);
                    }
                }
            }
            Event::Resize(..) => {
                self.refresh_geometry();
                self.redraw_all();
            }
            // tmux repaints the pane (wiping our image) when it regains focus
            // after a window switch, zoom, etc. Put the image back.
            Event::FocusGained => self.redraw_all(),
            _ => {}
        }
    }

    fn redraw_all(&mut self) {
        self.need_clear = true;
        self.shown = None;
        self.status_cache.clear();
        self.dirty = true;
    }

    fn on_done(&mut self, done: Done) {
        match done {
            Done::Frame { key, png } => match png {
                Ok(png) => {
                    self.cache.put(key, png);
                }
                Err(e) => {
                    if key.generation == self.doc.generation && key.page == self.view.page {
                        self.msg = Some(Msg::Sticky(format!("render failed: {e:#}")));
                    }
                }
            },
            Done::Crop {
                generation,
                page,
                crop,
            } => {
                // A failed crop detection just means "don't crop this page".
                self.crops
                    .insert((generation, page), crop.unwrap_or(CropBox::FULL));
                self.dirty = true;
            }
        }
    }

    fn on_doc(&mut self, ev: DocEvent) {
        match ev {
            DocEvent::Loaded(doc) => {
                let old_gen = self.doc.generation;
                self.doc = doc;
                self.view.clamp_page(self.doc.pages.len());
                self.crops.retain(|(g, _), _| *g != old_gen);
                self.msg = Some(Msg::Flash("reloaded".into(), Instant::now()));
                self.dirty = true;
                // Old frames stay in the LRU and age out; `shown` stays on screen
                // until the new generation's frame is ready.
            }
            DocEvent::Failed(e) => {
                self.msg = Some(Msg::Sticky(format!("reload failed: {e}")));
            }
        }
    }

    // ---- output --------------------------------------------------------

    fn present(&mut self, out: &mut impl Write) -> Result<()> {
        if self.help {
            if self.need_clear {
                term::clear_rows(out, self.geom.cols, self.geom.rows)?;
                term::draw_help(out, self.geom, HELP)?;
                self.need_clear = false;
                out.flush()?;
            }
            return Ok(());
        }
        let mut wrote = false;
        if self.need_clear {
            term::clear_image_area(out, self.geom)?;
            self.need_clear = false;
            self.status_cache.clear();
            wrote = true;
        }
        if let Some((key, layout)) = self.target(&self.view) {
            let is_shown = self.shown.as_ref().is_some_and(|s| s.key == key);
            if !is_shown && let Some(png) = self.cache.get(&key).cloned() {
                let same_place = self.shown.as_ref().is_some_and(|s| {
                    let a = &s.layout;
                    (a.col0, a.row0, a.img_cols, a.img_rows)
                        == (layout.col0, layout.row0, layout.img_cols, layout.img_rows)
                });
                if self.shown.is_some() && !same_place {
                    term::clear_image_area(out, self.geom)?;
                }
                // In tmux the image is placed in outer-terminal coordinates,
                // so add this pane's offset (queried fresh: panes move).
                let (ox, oy) = if self.cfg.encoder.tmux {
                    crate::env::pane_origin().unwrap_or((0, 0))
                } else {
                    (0, 0)
                };
                let at = (ox + layout.col0, oy + layout.row0);
                let img = self
                    .cfg
                    .encoder
                    .image(&png, layout.img_cols, layout.img_rows, at);
                out.write_all(&img)?;
                self.shown = Some(Shown { key, layout });
                self.status_cache.clear();
                wrote = true;
            }
        }
        let (left, right) = self.status_text();
        let combined = format!("{left}\0{right}");
        if self.show_status && combined != self.status_cache {
            term::draw_status(out, self.geom, &left, &right)?;
            self.status_cache = combined;
            wrote = true;
        }
        if wrote {
            out.flush()?;
        }
        Ok(())
    }

    fn status_text(&self) -> (String, String) {
        let mut left = format!(" {}", self.cfg.file_name);
        match &self.msg {
            Some(Msg::Flash(m, _)) | Some(Msg::Sticky(m)) => {
                left.push_str("  │ ");
                left.push_str(m);
            }
            None => {}
        }
        let mut flags = Vec::new();
        let busy = self
            .target(&self.view)
            .map(|(k, _)| !self.cache.contains(&k))
            .unwrap_or(true);
        if busy {
            flags.push("…");
        }
        let pending = self.parser.pending();
        if !pending.is_empty() {
            flags.push(&pending);
        }
        flags.push(match self.view.fit {
            Fit::Page => "fit",
            Fit::Width => "fill",
        });
        let rot = format!("rot{}", u16::from(self.view.rotation) * 90);
        if self.view.rotation != 0 {
            flags.push(&rot);
        }
        if self.view.crop {
            flags.push("crop");
        }
        if self.view.invert {
            flags.push("inv");
        }
        let zoom = match self.view.fixed_dpi {
            Some(d) => format!("{:.0}dpi×{:.0}%", d, self.view.zoom * 100.0),
            None => format!("{:.0}%", self.view.zoom * 100.0),
        };
        let right = format!(
            "{}  {}/{}  {} ",
            flags.join(" "),
            self.view.page + 1,
            self.doc.pages.len(),
            zoom
        );
        (left, right)
    }
}
