//! Main loop and state machine.
//!
//! Invariant: whatever is on screen stays there until its replacement is fully
//! rendered. Nothing ever clears the image except a geometry change.

use crate::graphics::{Encoder, KITTY_IDS};
use crate::hints::{self, HintMode, UriAction};
use crate::jumps::Jumplist;
use crate::keys::{Action, Edge, HELP, Key, Parser};
use crate::nav::{Dest, LinkTarget, NavData, NavSource};
use crate::outline::{self, Popup};
use crate::pdf::Rasterizer;
use crate::render::{self, Done, FrameKey, Gray, Job, Pixels, Pool, PreviewKey};
use crate::reply::{Feed, ReplyFilter};
use crate::term::{self, CellOverride, LineStyle};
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
    /// How images get to the terminal at startup.
    pub transport: Transport,
    pub cells: CellOverride,
    pub warning: Option<&'static str>,
    pub pan_step: f64,
}

/// How image data reaches the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    /// Raw RGB in a temp file the terminal reads and deletes (kitty `t=t`):
    /// only the file name crosses the connection. Needs a kitty-protocol
    /// terminal on this machine.
    File,
    /// PNGs through the terminal connection.
    Inline,
}

/// An image upload the terminal hasn't confirmed reading yet.
struct Pending {
    id: u32,
    sent: Instant,
    /// For `Transport::File`: the temp file, which the terminal deletes once
    /// it has read it. `None`: an inline upload waiting for its reply.
    file: Option<std::path::PathBuf>,
}

struct Shown {
    key: FrameKey,
    layout: Layout,
    /// Which of `KITTY_IDS` the frame was sent as.
    id: u32,
    /// A small grey preview frame, to be replaced by the full one.
    preview: bool,
}

enum Msg {
    Flash(String, Instant),
    Sticky(String),
}

/// What has the keyboard (and, for overlays, the screen).
enum Mode {
    Normal,
    Help,
    Outline(Popup),
    Hints(HintMode),
}

const NO_HYPERREF: &str = "(compile with hyperref)";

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
    cache: LruCache<FrameKey, Arc<Pixels>>,
    crops: HashMap<(u64, usize), CropBox>,
    shown: Option<Shown>,
    need_clear: bool,
    dirty: bool,
    status_cache: String,
    msg: Option<Msg>,
    show_status: bool,
    mode: Mode,
    /// Outline + links, tagged with the document generation they came from.
    nav: Option<(u64, Arc<NavData>)>,
    jumps: Jumplist,
    /// The outline list or hint labels need drawing.
    overlay_dirty: bool,
    /// Hint label cells currently on screen: (col, row, len).
    labels_drawn: Vec<(u16, u16, usize)>,
    /// Label cells to blank before the next image is emitted.
    blank_queue: Vec<(u16, u16, usize)>,
    quit: Arc<AtomicBool>,
    /// Takes the terminal's replies out of the key stream.
    replies: ReplyFilter,
    /// The image upload to wait for before sending another.
    awaiting: Option<Pending>,
    transport: Transport,
    /// Uploads in a row that timed out with no reply. At `ACK_GIVE_UP`, stop
    /// waiting for replies: this terminal doesn't send them.
    unacked: u32,
    /// Small grey whole pages that preview frames are cropped from.
    previews: LruCache<PreviewKey, Arc<Gray>>,
    /// When the last motion key (`hjkl`, page flips, …) was applied.
    last_motion: Option<Instant>,
    /// A motion key is being held (or tapped fast): show preview frames.
    moving: bool,
    /// When the last preview frame was sent.
    preview_sent: Option<Instant>,
}

const FLASH: Duration = Duration::from_millis(1500);

/// How long to hold the next frame back waiting for the last one's reply.
const ACK_TIMEOUT: Duration = Duration::from_millis(750);
const ACK_GIVE_UP: u32 = 3;
/// A terminal on this machine reads a temp file within milliseconds; one
/// still there after this can't see our files (ssh) or doesn't do `t=t`.
const FILE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Most memory the frame cache may hold (raw frames are ~5MB each).
const CACHE_BYTES: usize = 96 << 20;

/// Motion keys closer together than this count as holding the key down
/// (key repeat); moving ends once none has arrived for this long.
const REPEAT_GAP: Duration = Duration::from_millis(200);
/// While moving, preview frames go out at most this often (~15 fps), and
/// never before the terminal has read the previous one.
const PREVIEW_INTERVAL: Duration = Duration::from_millis(66);

impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: Config,
        doc: Document,
        view: View,
        raster: Arc<dyn Rasterizer>,
        nav: Arc<dyn NavSource>,
        loader: Loader,
        doc_rx: Receiver<DocEvent>,
        quit: Arc<AtomicBool>,
    ) -> Result<App> {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let pool = Pool::new(2, raster, nav, done_tx);
        let geom = term::geometry(cfg.cells, true)?;
        let parser = Parser::new(cfg.pan_step);
        let msg = cfg.warning.map(|w| Msg::Sticky(w.to_string()));
        let transport = cfg.transport;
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
            mode: Mode::Normal,
            nav: None,
            jumps: Jumplist::default(),
            overlay_dirty: false,
            labels_drawn: Vec::new(),
            blank_queue: Vec::new(),
            quit,
            replies: ReplyFilter::default(),
            awaiting: None,
            transport,
            unacked: 0,
            previews: LruCache::new(NonZeroUsize::new(6).expect("nonzero")),
            last_motion: None,
            moving: false,
            preview_sent: None,
        })
    }

    pub fn run(&mut self) -> Result<()> {
        let mut out = BufWriter::with_capacity(1 << 20, std::io::stdout());
        while !self.quit.load(Ordering::Relaxed) {
            let tick = Instant::now();
            if self.dirty {
                self.dirty = false;
                self.schedule();
            }
            self.present(&mut out)?;
            let work = tick.elapsed();
            if work > Duration::from_millis(8) {
                trace!(
                    "SLOW tick: schedule+present took {:.1}ms",
                    work.as_secs_f64() * 1000.0
                );
            }

            if event::poll(Duration::from_millis(15))? {
                // Drain everything that's queued so key repeat doesn't lag.
                let mut n = 0;
                loop {
                    self.on_event(event::read()?);
                    n += 1;
                    if !event::poll(Duration::ZERO)? {
                        break;
                    }
                }
                if n > 1 {
                    trace!("drained {n} events in one tick");
                }
            }
            while let Ok(done) = self.done_rx.try_recv() {
                self.on_done(done);
            }
            while let Ok(ev) = self.doc_rx.try_recv() {
                self.on_doc(ev);
            }
            if self.moving && self.last_motion.is_some_and(|t| t.elapsed() > REPEAT_GAP) {
                trace!("motion settled: full quality");
                self.moving = false;
                self.dirty = true;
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
        let _s = span!("schedule");
        let n = self.doc.pages.len();
        let mut views = vec![self.view.clone()];
        for p in [self.view.page + 1, self.view.page.wrapping_sub(1)] {
            if p < n {
                let mut v = self.view.clone();
                v.goto(p, n);
                views.push(v);
            }
        }
        // When the page scrolls vertically, `k` at the top lands at the
        // bottom of the previous page: have that frame ready too.
        let scrolls = self
            .target(&self.view)
            .is_some_and(|(_, l)| l.content_h > l.view_h + 0.5);
        if scrolls && self.view.page > 0 {
            let mut v = self.view.clone();
            v.goto(self.view.page - 1, n);
            v.cy = 1.0;
            views.insert(2.min(views.len()), v);
        }
        let mut jobs = Vec::new();
        for v in &views {
            match self.target(v) {
                Some((key, _)) if self.moving => {
                    let key = PreviewKey::of(&key);
                    let job = Job::Preview {
                        key,
                        path: self.doc.snapshot.clone(),
                    };
                    if !self.previews.contains(&key) && !jobs.contains(&job) {
                        jobs.push(job);
                    }
                }
                Some((key, _)) if self.cache.contains(&key) => {}
                Some((key, _)) => jobs.push(Job::Frame {
                    key,
                    path: self.doc.snapshot.clone(),
                    raw: self.transport == Transport::File,
                }),
                None => jobs.push(Job::Crop {
                    generation: self.doc.generation,
                    page: v.page,
                    path: self.doc.snapshot.clone(),
                }),
            }
        }
        if self.nav.as_ref().map(|(g, _)| *g) != Some(self.doc.generation) {
            // Right after the current frame: it's quick and the keys need it.
            jobs.insert(
                jobs.len().min(1),
                Job::Nav {
                    generation: self.doc.generation,
                    path: self.doc.snapshot.clone(),
                },
            );
        }
        self.pool.set_jobs(jobs);
    }

    fn apply(&mut self, a: Action) {
        let n = self.doc.pages.len();
        let motion = matches!(a, Action::Next(_) | Action::Prev(_) | Action::Scroll { .. });
        if motion {
            let now = Instant::now();
            let repeat = self.last_motion.is_some_and(|t| now - t < REPEAT_GAP);
            if repeat && !self.moving {
                trace!("motion started: preview frames");
            }
            self.moving |= repeat;
            self.last_motion = Some(now);
        } else {
            self.moving = false;
            self.last_motion = None;
        }
        match a {
            Action::Next(k) => self.view.flip(true, k, n),
            Action::Prev(k) => self.view.flip(false, k, n),
            Action::Scroll { dir, step, n: k } => {
                // No layout until a cropped page's box is known (a moment);
                // like panning, the key does nothing until then.
                if let Some((_, l)) = self.target(&self.view) {
                    self.view.scroll(dir, step, k, &l, n);
                }
            }
            Action::Goto(p) => {
                self.jumps.record(self.view.mark());
                self.view.goto(p.saturating_sub(1), n);
            }
            Action::JumpBack(k) => match self.jumps.back(self.view.mark(), k) {
                Some(m) => self.view.restore(&m, n),
                None => self.flash("start of jumplist"),
            },
            Action::JumpForward(k) => match self.jumps.forward(self.view.mark(), k) {
                Some(m) => self.view.restore(&m, n),
                None => self.flash("end of jumplist"),
            },
            Action::Outline => self.open_outline(),
            Action::FollowLink => self.open_hints(),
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
                self.mode = Mode::Help;
                self.redraw_all();
            }
            Action::Suspend => {
                let _ = term::suspend();
                self.refresh_geometry();
                self.redraw_all();
            }
            Action::NotYet(m) => self.flash(m),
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
        if let Event::Key(k) = &ev {
            match self.replies.feed(k) {
                Feed::Pass => {}
                Feed::Swallowed => return,
                Feed::Reply(r) => {
                    trace!("terminal reply: id {:?} {}", r.id, r.message);
                    if !r.ok() {
                        trace!("image upload failed: {}", r.message);
                    }
                    if self
                        .awaiting
                        .as_ref()
                        .is_some_and(|p| p.file.is_none() && r.id == Some(p.id))
                    {
                        self.awaiting = None;
                    }
                    self.unacked = 0;
                    return;
                }
            }
        }
        match ev {
            // Normally Ctrl-C arrives as SIGINT (see term::keep_ctrl_c_signal);
            // if it arrives as a key, it still quits from every mode.
            Event::Key(k) if Key::from_event(k) == Some(Key::Ctrl('c')) => {
                self.quit.store(true, Ordering::Relaxed);
            }
            Event::Key(k) => {
                if let Some(key) = Key::from_event(k) {
                    crate::debug::key_pressed(&key);
                    self.on_key(key);
                }
            }
            Event::Resize(..) => {
                // Label positions are stale after a resize.
                if matches!(self.mode, Mode::Hints(_)) {
                    self.exit_hints();
                }
                self.refresh_geometry();
                if let Mode::Outline(p) = &mut self.mode
                    && let Some((_, nav)) = &self.nav
                {
                    p.scroll(nav.outline.len(), list_height(self.geom));
                }
                self.redraw_all();
            }
            // tmux repaints the pane (wiping our image) when it regains focus
            // after a window switch, zoom, etc. Put the image back.
            Event::FocusGained => self.redraw_all(),
            _ => {}
        }
    }

    fn on_key(&mut self, key: Key) {
        match &mut self.mode {
            Mode::Normal => {
                if let Some(a) = self.parser.feed(key) {
                    self.apply(a);
                }
            }
            Mode::Help => {
                // Any key closes the help overlay.
                self.mode = Mode::Normal;
                self.redraw_all();
            }
            Mode::Outline(p) => {
                let Some((_, nav)) = self.nav.clone() else {
                    self.close_overlay();
                    return;
                };
                match p.feed(key, &nav.outline, list_height(self.geom)) {
                    outline::Cmd::None => self.overlay_dirty = true,
                    outline::Cmd::Close => self.close_overlay(),
                    outline::Cmd::NoTarget => self.flash("that entry has no target"),
                    outline::Cmd::Jump(i) => {
                        self.close_overlay();
                        if let Some(d) = nav.outline[i].dest {
                            self.jump_to(d);
                        }
                    }
                }
                self.status_cache.clear();
            }
            Mode::Hints(m) => {
                match m.feed(key) {
                    hints::Cmd::Narrowed => {
                        // Erase every label, put the image back, redraw the survivors.
                        self.blank_queue.append(&mut self.labels_drawn);
                        self.shown = None;
                        self.overlay_dirty = true;
                    }
                    hints::Cmd::Cancel => self.exit_hints(),
                    hints::Cmd::Follow(i) => {
                        self.exit_hints();
                        self.follow(i);
                    }
                }
                self.status_cache.clear();
            }
        }
    }

    fn flash(&mut self, m: impl Into<String>) {
        self.msg = Some(Msg::Flash(m.into(), Instant::now()));
    }

    fn close_overlay(&mut self) {
        self.mode = Mode::Normal;
        self.redraw_all();
    }

    /// Record the current position, then land with `d` at the top of the view.
    fn jump_to(&mut self, d: Dest) {
        let n = self.doc.pages.len();
        if d.page >= n {
            self.flash("link target is past the end (document changed?)");
            return;
        }
        self.jumps.record(self.view.mark());
        let crop = self.crop_for(d.page).unwrap_or(CropBox::FULL);
        let page = self.doc.pages[d.page];
        self.view.goto_dest(&d, n, page, crop, self.geom);
        if let Some((_, l)) = self.target(&self.view) {
            crate::trace!(
                "jump to {d:?}: view top at y = {:.1} pt",
                l.oy / l.content_h * page.h
            );
        }
        self.dirty = true;
    }

    fn open_outline(&mut self) {
        let Some((_, nav)) = self.nav.clone() else {
            self.flash("outline loading…");
            return;
        };
        if nav.outline.is_empty() {
            self.flash(format!("no outline in this PDF {NO_HYPERREF}"));
            return;
        }
        // Which entries are at or before the top of the current view.
        let page = self.view.page;
        let top = self
            .target(&self.view)
            .map(|(_, l)| l.oy / l.content_h)
            .unwrap_or(0.0);
        let before: Vec<bool> = nav
            .outline
            .iter()
            .map(|it| match it.dest {
                Some(d) if d.page < page => true,
                Some(d) if d.page == page && d.page < self.doc.pages.len() => {
                    let crop = self.crop_for(d.page).unwrap_or(CropBox::FULL);
                    let (_, fy) = self
                        .view
                        .content_point(self.doc.pages[d.page], crop, d.x, d.y);
                    fy.unwrap_or(0.0) <= top + 1e-3
                }
                _ => false,
            })
            .collect();
        let mut p = Popup::new(&before);
        p.scroll(nav.outline.len(), list_height(self.geom));
        self.mode = Mode::Outline(p);
        self.redraw_all();
    }

    fn open_hints(&mut self) {
        let nav = match &self.nav {
            Some((g, nav)) if *g == self.doc.generation => nav.clone(),
            _ => {
                self.flash("links loading…");
                return;
            }
        };
        if !nav.has_links() {
            self.flash(format!("no links in this PDF {NO_HYPERREF}"));
            return;
        }
        let page = self.view.page;
        let Some((_, layout)) = self.target(&self.view) else {
            self.flash("still rendering…");
            return;
        };
        let crop = self.crop_for(page).unwrap_or(CropBox::FULL);
        let links = nav.links.get(page).map(Vec::as_slice).unwrap_or(&[]);
        let hs = hints::place(links, &self.view, self.doc.pages[page], crop, &layout);
        if hs.is_empty() {
            self.flash("no links in view");
            return;
        }
        self.mode = Mode::Hints(HintMode::new(hs));
        self.overlay_dirty = true;
        self.status_cache.clear();
    }

    /// Leave hint mode: erase the labels and put the image back under them.
    fn exit_hints(&mut self) {
        self.mode = Mode::Normal;
        self.blank_queue.append(&mut self.labels_drawn);
        self.shown = None;
        self.status_cache.clear();
    }

    fn follow(&mut self, i: usize) {
        let Some(link) = self
            .nav
            .as_ref()
            .and_then(|(_, n)| n.links.get(self.view.page)?.get(i).cloned())
        else {
            return;
        };
        match link.target {
            LinkTarget::Internal(d) => self.jump_to(d),
            LinkTarget::Uri(u) => match hints::check_uri(&u) {
                UriAction::Open => match open_uri(&u) {
                    Ok(()) => self.flash(format!("opened {u}")),
                    Err(e) => self.msg = Some(Msg::Sticky(format!("couldn't open {u}: {e}"))),
                },
                UriAction::Refuse(what) => self.flash(format!("won't open {what}")),
            },
            t @ LinkTarget::Unsupported(_) => {
                self.flash(format!("can't follow {}", hints::describe(&t)))
            }
        }
    }

    fn redraw_all(&mut self) {
        self.need_clear = true;
        self.shown = None;
        self.status_cache.clear();
        self.overlay_dirty = true;
        self.dirty = true;
    }

    fn on_done(&mut self, done: Done) {
        match done {
            Done::Preview { key, page } => match page {
                Ok(page) => {
                    trace!("done preview p{} {}x{}", key.page + 1, page.w, page.h);
                    self.previews.put(key, page);
                }
                Err(e) => trace!("preview p{} failed: {e:#}", key.page + 1),
            },
            Done::Frame { key, frame } => match frame {
                Ok(frame) => {
                    let current = self.target(&self.view).is_some_and(|(k, _)| k == key);
                    trace!(
                        "done frame p{} y{} {}KB {}{}",
                        key.page + 1,
                        key.window.y,
                        frame.size() / 1024,
                        if matches!(*frame, Pixels::Raw(_)) {
                            "raw"
                        } else {
                            "png"
                        },
                        if current {
                            " (current view)"
                        } else {
                            " (prefetch/stale)"
                        }
                    );
                    // A frame rendered for the other transport is no use.
                    let raw = matches!(*frame, Pixels::Raw(_));
                    if raw == (self.transport == Transport::File) {
                        self.cache_put(key, frame);
                    }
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
            Done::Nav { generation, nav } => {
                if self.nav.as_ref().is_some_and(|(g, _)| *g >= generation) {
                    return; // stale
                }
                let nav = match nav {
                    Ok(n) => n,
                    Err(e) => {
                        self.msg = Some(Msg::Sticky(format!("couldn't read outline/links: {e:#}")));
                        NavData::default()
                    }
                };
                let old = self.nav.replace((generation, Arc::new(nav)));
                if let Mode::Outline(p) = &mut self.mode
                    && let (Some((_, old)), Some((_, new))) = (old, &self.nav)
                {
                    if new.outline.is_empty() {
                        self.close_overlay();
                    } else {
                        p.reselect(&old.outline, &new.outline, list_height(self.geom));
                        self.overlay_dirty = true;
                    }
                }
            }
        }
    }

    fn on_doc(&mut self, ev: DocEvent) {
        match ev {
            DocEvent::Loaded(doc) => {
                let old_gen = self.doc.generation;
                self.doc = doc;
                self.view.clamp_page(self.doc.pages.len());
                // Link positions may have moved.
                if matches!(self.mode, Mode::Hints(_)) {
                    self.exit_hints();
                }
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
        match &self.mode {
            Mode::Help => {
                if self.need_clear {
                    term::clear_rows(out, self.geom.cols, self.geom.rows)?;
                    term::draw_help(out, self.geom, HELP)?;
                    self.need_clear = false;
                    out.flush()?;
                }
                return Ok(());
            }
            Mode::Outline(_) => return self.present_outline(out),
            _ => {}
        }
        let mut wrote = false;
        if self.need_clear {
            term::clear_image_area(out, self.geom)?;
            self.need_clear = false;
            self.status_cache.clear();
            // The clear wiped any labels too.
            self.labels_drawn.clear();
            self.blank_queue.clear();
            self.overlay_dirty = true;
            wrote = true;
        }
        if !self.blank_queue.is_empty() {
            term::blank_cells(out, &self.blank_queue)?;
            self.blank_queue.clear();
            wrote = true;
        }
        let mut image_written = false;
        // One upload in flight at a time. Inside tmux our writes never block
        // (tmux queues everything for the outer terminal), so without this a
        // burst of keys queues one full image per key and the terminal draws
        // them all in turn. Waiting for the reply instead collapses the burst
        // into a single frame of wherever the view ends up.
        self.check_pending();
        if self.awaiting.is_none()
            && let Some((key, layout)) = self.target(&self.view)
        {
            let frame = if self.moving {
                self.preview_frame(&key)
            } else {
                self.full_frame(&key)
            };
            if let Some((frame, preview)) = frame {
                let _s = span!(
                    "paint",
                    "p{} y{}{}",
                    key.page + 1,
                    key.window.y,
                    if preview { " preview" } else { "" }
                );
                let same_place = self.shown.as_ref().is_some_and(|s| {
                    let a = &s.layout;
                    (a.col0, a.row0, a.img_cols, a.img_rows)
                        == (layout.col0, layout.row0, layout.img_cols, layout.img_rows)
                });
                if self.shown.is_some() && !same_place {
                    term::clear_image_area(out, self.geom)?;
                }
                // iTerm2 in tmux places images in outer-terminal coordinates,
                // so add this pane's offset (queried fresh: panes move).
                let (ox, oy) = if self.cfg.encoder.outer_coords() {
                    crate::env::pane_origin().unwrap_or((0, 0))
                } else {
                    (0, 0)
                };
                let at = (ox + layout.col0, oy + layout.row0);
                // Alternate kitty IDs so the old frame stays up until the new
                // one's placeholders replace it, then free the old one.
                let prev = self.shown.as_ref().map(|s| s.id);
                let id = if prev == Some(KITTY_IDS[0]) {
                    KITTY_IDS[1]
                } else {
                    KITTY_IDS[0]
                };
                let enc = self.cfg.encoder;
                let (bytes, pending) = match &*frame {
                    Pixels::Raw(rgb) => {
                        let file = {
                            let _s = span!("  write temp file", "{}KB", rgb.data.len() / 1024);
                            crate::graphics::write_temp(&rgb.data)
                        };
                        let file = match file {
                            Ok(f) => f,
                            Err(e) => {
                                trace!("can't write temp file ({e}): sending images inline");
                                self.go_inline();
                                return Ok(());
                            }
                        };
                        let bytes = enc.image_file(
                            &file,
                            rgb.w,
                            rgb.h,
                            layout.img_cols,
                            layout.img_rows,
                            at,
                            id,
                        );
                        (bytes, Some(Some(file)))
                    }
                    Pixels::Png(png) => {
                        // Replies inside tmux go to the focused pane; only ask
                        // for one when that's us.
                        let ack = enc.acks()
                            && self.unacked < ACK_GIVE_UP
                            && (!enc.tmux || crate::env::replies_reach_pane());
                        let _s = span!("  encode image", "{}KB png", png.len() / 1024);
                        let bytes = enc.image(png, layout.img_cols, layout.img_rows, at, id, ack);
                        (bytes, ack.then_some(None))
                    }
                };
                trace!("  image escape: {}KB", bytes.len() / 1024);
                out.write_all(&bytes)?;
                if let Some(old) = prev {
                    out.write_all(&enc.release(old))?;
                }
                self.shown = Some(Shown {
                    key,
                    layout,
                    id,
                    preview,
                });
                if preview {
                    self.preview_sent = Some(Instant::now());
                }
                if let Some(file) = pending {
                    self.awaiting = Some(Pending {
                        id,
                        sent: Instant::now(),
                        file,
                    });
                }
                self.status_cache.clear();
                wrote = true;
                image_written = true;
            }
        }
        if let Mode::Hints(m) = &self.mode
            && (self.overlay_dirty || image_written)
            && self.shown.is_some()
        {
            let labels: Vec<(u16, u16, &str)> = m
                .visible()
                .map(|h| (h.col, h.row, h.label.as_str()))
                .collect();
            term::draw_hint_labels(out, labels.iter().copied())?;
            self.labels_drawn = labels
                .iter()
                .map(|&(c, r, l)| (c, r, l.chars().count()))
                .collect();
            self.overlay_dirty = false;
            wrote = true;
        }
        let (left, right) = self.status_text();
        let combined = format!("{left}\0{right}");
        if self.show_status && combined != self.status_cache {
            term::draw_status(out, self.geom, &left, &right)?;
            self.status_cache = combined;
            wrote = true;
        }
        if wrote {
            let _s = span!("  flush");
            out.flush()?;
        }
        if image_written {
            crate::debug::frame_painted();
        }
        Ok(())
    }

    /// Settle the upload in flight, if the terminal has read it or we've
    /// waited long enough.
    fn check_pending(&mut self) {
        let Some(p) = &self.awaiting else {
            return;
        };
        let waited = p.sent.elapsed();
        match &p.file {
            Some(file) if !file.exists() => {
                trace!("  terminal read image {} after {waited:?}", p.id);
                self.awaiting = None;
            }
            Some(file) if waited > FILE_TIMEOUT => {
                let _ = std::fs::remove_file(file);
                self.awaiting = None;
                if self.cfg.encoder.tmux && !crate::env::any_client_attached() {
                    // Nobody to read it. Paint again when someone attaches.
                    trace!("temp file unread, but no tmux client attached");
                    self.shown = None;
                } else {
                    trace!("terminal didn't read the temp file: sending images inline");
                    self.go_inline();
                }
            }
            Some(_) => {}
            None if waited > ACK_TIMEOUT => {
                self.unacked += 1;
                trace!(
                    "no reply to image upload after {ACK_TIMEOUT:?} ({} in a row)",
                    self.unacked
                );
                self.awaiting = None;
            }
            None => {}
        }
    }

    /// Switch to `Transport::Inline` for good, and repaint.
    fn go_inline(&mut self) {
        self.transport = Transport::Inline;
        self.cache.clear();
        self.shown = None;
        self.dirty = true;
    }

    fn cache_put(&mut self, key: FrameKey, frame: Arc<Pixels>) {
        self.cache.put(key, frame);
        while self.cache.len() > 1
            && self.cache.iter().map(|(_, f)| f.size()).sum::<usize>() > CACHE_BYTES
        {
            self.cache.pop_lru();
        }
    }

    /// The full frame for `key`, if it's rendered and not already up.
    fn full_frame(&mut self, key: &FrameKey) -> Option<(Arc<Pixels>, bool)> {
        if self
            .shown
            .as_ref()
            .is_some_and(|s| s.key == *key && !s.preview)
        {
            return None;
        }
        let frame = self.cache.get(key).cloned();
        if frame.is_none() {
            trace_once_per_key(key);
        }
        Some((frame?, false))
    }

    /// A preview frame for `key`, if one is due: nothing for this view is up
    /// yet, `PREVIEW_INTERVAL` has passed, and its page's preview is rendered.
    fn preview_frame(&mut self, key: &FrameKey) -> Option<(Arc<Pixels>, bool)> {
        if self.shown.as_ref().is_some_and(|s| s.key == *key) {
            return None;
        }
        if self
            .preview_sent
            .is_some_and(|t| t.elapsed() < PREVIEW_INTERVAL)
        {
            return None;
        }
        let page = self.previews.get(&PreviewKey::of(key))?.clone();
        let _s = span!("  preview crop");
        match render::preview_frame(&page, key, self.transport == Transport::File) {
            Ok(frame) => Some((Arc::new(frame), true)),
            Err(e) => {
                trace!("preview frame failed: {e:#}");
                None
            }
        }
    }

    fn present_outline(&mut self, out: &mut impl Write) -> Result<()> {
        let Mode::Outline(p) = &self.mode else {
            return Ok(());
        };
        let mut wrote = false;
        if self.need_clear {
            term::clear_image_area(out, self.geom)?;
            self.need_clear = false;
            self.status_cache.clear();
            self.labels_drawn.clear();
            self.blank_queue.clear();
            self.overlay_dirty = true;
            wrote = true;
        }
        if self.overlay_dirty
            && let Some((_, nav)) = &self.nav
        {
            let width = self.geom.cols as usize;
            let lines: Vec<(String, LineStyle)> = nav
                .outline
                .iter()
                .enumerate()
                .skip(p.top)
                .take(list_height(self.geom))
                .map(|(i, it)| {
                    let st = if i == p.sel {
                        LineStyle::Selected
                    } else if it.dest.is_none() {
                        LineStyle::Dim
                    } else {
                        LineStyle::Normal
                    };
                    (outline::line(it, width), st)
                })
                .collect();
            let header = " Contents   j/k move · Enter jump · Esc close";
            term::draw_outline(out, self.geom, header, &lines)?;
            self.overlay_dirty = false;
            wrote = true;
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
        match &self.mode {
            Mode::Outline(p) => {
                let n = self.nav.as_ref().map_or(0, |(_, n)| n.outline.len());
                let pending = p.pending();
                return (left, format!("{pending}  contents  {}/{n} ", p.sel + 1));
            }
            Mode::Hints(m) => {
                return (left, format!("follow: {}_ ", m.typed));
            }
            _ => {}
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

/// Rows available for outline entries (image area minus the header row).
fn list_height(g: Geometry) -> usize {
    (g.image_rows() as usize).saturating_sub(1).max(1)
}

/// Hand a URL to the desktop's opener (`open` on macOS, `xdg-open` elsewhere)
/// for the default browser / mail client. No shell is involved; the caller has
/// already checked the scheme.
fn open_uri(uri: &str) -> std::io::Result<()> {
    use std::process::{Command, Stdio};
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut child = Command::new(opener)
        .arg(uri)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

impl Drop for App {
    fn drop(&mut self) {
        crate::graphics::remove_temp_files();
    }
}

/// Log "waiting on render" once per frame key, not once per 15ms tick.
fn trace_once_per_key(key: &FrameKey) {
    #[cfg(any(debug_assertions, feature = "trace"))]
    {
        use std::sync::Mutex;
        static LAST: Mutex<Option<FrameKey>> = Mutex::new(None);
        if let Ok(mut last) = LAST.lock()
            && *last != Some(*key)
        {
            *last = Some(*key);
            trace!(
                "cache MISS p{} y{}: waiting on render",
                key.page + 1,
                key.window.y
            );
        }
    }
    let _ = key;
}
