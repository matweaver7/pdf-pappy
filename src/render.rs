//! Background rendering: worker pool, job queue, image post-processing.
//!
//! The main thread owns the cache. It replaces the job queue wholesale every
//! time the set of wanted frames changes, so jobs for pages the user has left
//! are dropped before they start.

use crate::nav::{NavData, NavSource};
use crate::pdf::{PxRect, Rasterizer, Rgb};
use crate::view::CropBox;
use anyhow::Result;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};

/// Identifies one rendered frame. A new document generation means new keys,
/// so reloads invalidate the cache without any explicit purge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameKey {
    pub generation: u64,
    pub page: usize,
    pub dpi_milli: u64,
    pub window: PxRect,
    pub invert: bool,
    /// Quarter turns clockwise applied after rasterizing.
    pub rotation: u8,
}

impl FrameKey {
    pub fn new(
        generation: u64,
        page: usize,
        dpi: f64,
        window: PxRect,
        invert: bool,
        rotation: u8,
    ) -> Self {
        FrameKey {
            generation,
            page,
            dpi_milli: (dpi * 1000.0).round() as u64,
            window,
            invert,
            rotation: rotation % 4,
        }
    }
    pub fn dpi(&self) -> f64 {
        self.dpi_milli as f64 / 1000.0
    }
}

/// Preview frames (shown while a motion key is held) are rendered at this
/// fraction of the full frame's resolution.
pub const PREVIEW_SHRINK: f64 = 3.0;

/// A whole page rasterized small and grey, which preview frames are cropped
/// from: holding `j` then needs one `pdftoppm` run per page, not per frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PreviewKey {
    pub generation: u64,
    pub page: usize,
    /// The *full* frame's DPI; the page is rasterized at this over
    /// `PREVIEW_SHRINK`.
    pub dpi_milli: u64,
}

impl PreviewKey {
    pub fn of(key: &FrameKey) -> Self {
        PreviewKey {
            generation: key.generation,
            page: key.page,
            dpi_milli: key.dpi_milli,
        }
    }
    fn dpi(&self) -> f64 {
        self.dpi_milli as f64 / 1000.0 / PREVIEW_SHRINK
    }
}

/// An 8-bit greyscale raster.
pub struct Gray {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

/// A rendered frame, in the form it will be sent.
pub enum Pixels {
    /// Raw 8-bit RGB, written to a temp file the terminal reads itself.
    Raw(Rgb),
    /// A PNG sent through the terminal connection.
    Png(Vec<u8>),
}

impl Pixels {
    /// Bytes held in memory.
    pub fn size(&self) -> usize {
        match self {
            Pixels::Raw(rgb) => rgb.data.len(),
            Pixels::Png(png) => png.len(),
        }
    }

    fn from_rgb(rgb: Rgb, raw: bool) -> Result<Pixels> {
        Ok(if raw {
            Pixels::Raw(rgb)
        } else {
            Pixels::Png(encode_png(&rgb)?)
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    Frame {
        key: FrameKey,
        path: PathBuf,
        /// Keep it as raw RGB (`Pixels::Raw`) instead of encoding a PNG.
        raw: bool,
    },
    Preview {
        key: PreviewKey,
        path: PathBuf,
    },
    Crop {
        generation: u64,
        page: usize,
        path: PathBuf,
    },
    /// Extract outline + links for a document generation.
    Nav {
        generation: u64,
        path: PathBuf,
    },
}

pub enum Done {
    Frame {
        key: FrameKey,
        frame: Result<Arc<Pixels>>,
    },
    Preview {
        key: PreviewKey,
        page: Result<Arc<Gray>>,
    },
    Crop {
        generation: u64,
        page: usize,
        crop: Result<CropBox>,
    },
    Nav {
        generation: u64,
        nav: Result<NavData>,
    },
}

struct Queue {
    jobs: Vec<Job>, // front = highest priority
    running: Vec<Job>,
    shutdown: bool,
}

pub struct Pool {
    shared: Arc<(Mutex<Queue>, Condvar)>,
    workers: Vec<std::thread::JoinHandle<()>>,
}

impl Pool {
    pub fn new(
        n: usize,
        raster: Arc<dyn Rasterizer>,
        nav: Arc<dyn NavSource>,
        tx: Sender<Done>,
    ) -> Pool {
        let queue = Queue {
            jobs: Vec::new(),
            running: Vec::new(),
            shutdown: false,
        };
        let shared = Arc::new((Mutex::new(queue), Condvar::new()));
        let workers = (0..n)
            .map(|i| {
                let shared = shared.clone();
                let raster = raster.clone();
                let nav = nav.clone();
                let tx = tx.clone();
                let worker = move || {
                    while let Some(job) = next_job(&shared) {
                        let done = run(&*raster, &*nav, job.clone());
                        if let Ok(mut q) = shared.0.lock()
                            && let Some(i) = q.running.iter().position(|j| *j == job)
                        {
                            q.running.remove(i);
                        }
                        if tx.send(done).is_err() {
                            return;
                        }
                    }
                };
                std::thread::Builder::new()
                    .name(format!("render{i}"))
                    .spawn(worker)
                    .expect("spawn render worker")
            })
            .collect();
        Pool { shared, workers }
    }

    /// Replace the queue with `jobs` (in priority order). Jobs already
    /// running are not queued again.
    pub fn set_jobs(&self, mut jobs: Vec<Job>) {
        let (lock, cv) = &*self.shared;
        let mut q = lock.lock().expect("queue poisoned");
        jobs.retain(|j| !q.running.contains(j));
        crate::trace!(
            "set_jobs: {} queued (dropping {} stale), {} running: {}",
            jobs.len(),
            q.jobs.len(),
            q.running.len(),
            jobs.iter().map(describe).collect::<Vec<_>>().join(", ")
        );
        q.jobs = jobs;
        cv.notify_all();
    }
}

impl Drop for Pool {
    fn drop(&mut self) {
        let (lock, cv) = &*self.shared;
        if let Ok(mut q) = lock.lock() {
            q.shutdown = true;
            q.jobs.clear();
        }
        cv.notify_all();
        // Don't join: a worker may be blocked in a long pdftoppm; process exit cleans up.
        self.workers.clear();
    }
}

fn next_job(shared: &(Mutex<Queue>, Condvar)) -> Option<Job> {
    let (lock, cv) = shared;
    let mut q = lock.lock().ok()?;
    loop {
        if q.shutdown {
            return None;
        }
        if !q.jobs.is_empty() {
            let job = q.jobs.remove(0);
            q.running.push(job.clone());
            return Some(job);
        }
        q = cv.wait(q).ok()?;
    }
}

fn run(raster: &dyn Rasterizer, nav: &dyn NavSource, job: Job) -> Done {
    match job {
        Job::Frame { key, path, raw } => {
            let _s = span!(
                "job frame",
                "p{} {:.0}dpi {:?}",
                key.page + 1,
                key.dpi(),
                key.window
            );
            let frame = {
                let _s = span!("  pdftoppm");
                raster.render(&path, key.page + 1, key.dpi(), Some(key.window))
            }
            .and_then(|rgb| {
                let _s = span!(
                    "  postprocess",
                    "{}x{}{}",
                    rgb.w,
                    rgb.h,
                    if raw { " raw" } else { " +png" }
                );
                let mut rgb = rotate(rgb, key.rotation);
                if key.invert {
                    invert(&mut rgb);
                }
                Pixels::from_rgb(rgb, raw)
            })
            .map(Arc::new);
            Done::Frame { key, frame }
        }
        Job::Preview { key, path } => {
            let _s = span!("job preview", "p{} {:.0}dpi", key.page + 1, key.dpi());
            let page = raster
                .render(&path, key.page + 1, key.dpi(), None)
                .map(|rgb| Arc::new(to_gray(&rgb)));
            Done::Preview { key, page }
        }
        Job::Crop {
            generation,
            page,
            path,
        } => {
            let _s = span!("job crop", "p{}", page + 1);
            let crop = raster
                .render(&path, page + 1, CROP_DPI, None)
                .map(|rgb| detect_crop(&rgb));
            Done::Crop {
                generation,
                page,
                crop,
            }
        }
        Job::Nav { generation, path } => {
            let _s = span!("job nav", "gen {generation}");
            Done::Nav {
                generation,
                nav: crate::nav::extract_isolated(nav, &path),
            }
        }
    }
}

/// Short job label for the debug log.
#[cfg_attr(not(any(debug_assertions, feature = "trace")), allow(dead_code))]
fn describe(j: &Job) -> String {
    match j {
        Job::Frame { key, .. } => {
            format!("frame p{} y{}+{}", key.page + 1, key.window.y, key.window.h)
        }
        Job::Preview { key, .. } => format!("preview p{}", key.page + 1),
        Job::Crop { page, .. } => format!("crop p{}", page + 1),
        Job::Nav { .. } => "nav".into(),
    }
}

const CROP_DPI: f64 = 40.0;

/// Dark-mode inversion: invert luminance but keep hue roughly intact, and
/// avoid pure black/white extremes for comfort next to a dark terminal.
pub fn invert(rgb: &mut Rgb) {
    for px in rgb.data.as_chunks_mut::<3>().0 {
        let (r, g, b) = (px[0] as i32, px[1] as i32, px[2] as i32);
        // Invert, then shift hue back by 180° approximation: subtract from max+min.
        let mx = r.max(g).max(b);
        let mn = r.min(g).min(b);
        let s = 255 - mx - mn; // inverts lightness, preserves hue
        let map = |c: i32| {
            let v = (c + s).clamp(0, 255);
            // compress range to [24, 230]
            (24 + v * (230 - 24) / 255) as u8
        };
        px[0] = map(r);
        px[1] = map(g);
        px[2] = map(b);
    }
}

/// Rotate an RGB raster `q` quarter turns clockwise.
pub fn rotate(rgb: Rgb, q: u8) -> Rgb {
    let q = q % 4;
    if q == 0 {
        return rgb;
    }
    let (w, h) = (rgb.w as usize, rgb.h as usize);
    let (ow, oh) = if q == 2 { (w, h) } else { (h, w) };
    let mut out = vec![0u8; rgb.data.len()];
    for y in 0..h {
        for x in 0..w {
            let (ox, oy) = match q {
                1 => (h - 1 - y, x),
                2 => (w - 1 - x, h - 1 - y),
                _ => (y, w - 1 - x),
            };
            let src = (y * w + x) * 3;
            let dst = (oy * ow + ox) * 3;
            out[dst..dst + 3].copy_from_slice(&rgb.data[src..src + 3]);
        }
    }
    Rgb {
        w: ow as u32,
        h: oh as u32,
        data: out,
    }
}

pub fn to_gray(rgb: &Rgb) -> Gray {
    let data = rgb
        .data
        .as_chunks::<3>()
        .0
        .iter()
        .map(|p| ((p[0] as u32 * 299 + p[1] as u32 * 587 + p[2] as u32 * 114) / 1000) as u8)
        .collect();
    Gray {
        w: rgb.w,
        h: rgb.h,
        data,
    }
}

/// The preview frame for `key`: its window cut out of the small grey `page`,
/// then rotated and inverted like a full frame. Cheap enough for the main
/// thread (a few hundred thousand pixels at most).
pub fn preview_frame(page: &Gray, key: &FrameKey, raw: bool) -> Result<Pixels> {
    let s = 1.0 / PREVIEW_SHRINK;
    let w = key.window;
    let clamp_x = |v: f64| (v.max(0.0) as u32).min(page.w);
    let clamp_y = |v: f64| (v.max(0.0) as u32).min(page.h);
    let (x0, y0) = (
        clamp_x((w.x as f64 * s).floor()),
        clamp_y((w.y as f64 * s).floor()),
    );
    let x1 = clamp_x(((w.x + w.w) as f64 * s).ceil())
        .max(x0 + 1)
        .min(page.w);
    let y1 = clamp_y(((w.y + w.h) as f64 * s).ceil())
        .max(y0 + 1)
        .min(page.h);
    let (cw, ch) = (x1.saturating_sub(x0).max(1), y1.saturating_sub(y0).max(1));
    // Through RGB so rotation and inversion are shared with full frames.
    let mut data = Vec::with_capacity((cw * ch * 3) as usize);
    for y in y0..y0 + ch {
        for x in x0..x0 + cw {
            let v = page
                .data
                .get((y * page.w + x) as usize)
                .copied()
                .unwrap_or(255);
            data.extend_from_slice(&[v, v, v]);
        }
    }
    let mut rgb = rotate(Rgb { w: cw, h: ch, data }, key.rotation);
    if key.invert {
        invert(&mut rgb);
    }
    Pixels::from_rgb(rgb, raw)
}

/// PNG for sending through the terminal connection, where every byte counts:
/// greyscale when no pixel has colour (lossless, a third of the data), and
/// default compression (about a quarter smaller than fast, for more CPU on a
/// worker thread).
pub fn encode_png(rgb: &Rgb) -> Result<Vec<u8>> {
    let px = rgb.data.as_chunks::<3>().0;
    let grey = px.iter().all(|p| p[0] == p[1] && p[1] == p[2]);
    let gray_data: Vec<u8>;
    let (color, data) = if grey {
        gray_data = px.iter().map(|p| p[0]).collect();
        (png::ColorType::Grayscale, &gray_data[..])
    } else {
        (png::ColorType::Rgb, &rgb.data[..])
    };
    let mut out = Vec::with_capacity(data.len() / 4);
    {
        let mut enc = png::Encoder::new(&mut out, rgb.w, rgb.h);
        enc.set_color(color);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Balanced);
        let mut w = enc.write_header()?;
        w.write_image_data(data)?;
    }
    Ok(out)
}

/// Bounding box of non-background pixels, padded, as page fractions.
pub fn detect_crop(rgb: &Rgb) -> CropBox {
    let (w, h) = (rgb.w as usize, rgb.h as usize);
    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0usize, 0usize);
    for y in 0..h {
        let row = &rgb.data[y * w * 3..(y + 1) * w * 3];
        for (x, px) in row.as_chunks::<3>().0.iter().enumerate() {
            let luma = (px[0] as u32 * 299 + px[1] as u32 * 587 + px[2] as u32 * 114) / 1000;
            if luma < 245 {
                x0 = x0.min(x);
                x1 = x1.max(x + 1);
                y0 = y0.min(y);
                y1 = y1.max(y + 1);
            }
        }
    }
    if x1 <= x0 || y1 <= y0 {
        return CropBox::FULL; // blank page
    }
    let pad = 0.015;
    let fx = |v: usize| v as f64 / w as f64;
    let fy = |v: usize| v as f64 / h as f64;
    CropBox {
        x0: (fx(x0) - pad).max(0.0),
        y0: (fy(y0) - pad).max(0.0),
        x1: (fx(x1) + pad).min(1.0),
        y1: (fy(y1) + pad).min(1.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn white(w: u32, h: u32) -> Rgb {
        Rgb {
            w,
            h,
            data: vec![255; (w * h * 3) as usize],
        }
    }

    fn decode_gray(png: &[u8]) -> (u32, u32, Vec<u8>) {
        let mut r = png::Decoder::new(std::io::Cursor::new(png))
            .read_info()
            .unwrap();
        let mut buf = vec![0; r.output_buffer_size().unwrap()];
        let info = r.next_frame(&mut buf).unwrap();
        assert_eq!(info.color_type, png::ColorType::Grayscale);
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    fn png_of(p: Pixels) -> Vec<u8> {
        match p {
            Pixels::Png(png) => png,
            Pixels::Raw(_) => panic!("expected a PNG"),
        }
    }

    fn frame(x: u32, y: u32, w: u32, h: u32, rotation: u8) -> FrameKey {
        FrameKey::new(1, 0, 150.0, PxRect { x, y, w, h }, false, rotation)
    }

    /// 10x10 grey page whose pixel (x, y) has value y * 10 + x.
    fn ramp() -> Gray {
        Gray {
            w: 10,
            h: 10,
            data: (0..100).map(|i| i as u8).collect(),
        }
    }

    #[test]
    fn to_gray_uses_luma() {
        let rgb = Rgb {
            w: 2,
            h: 1,
            data: vec![255, 255, 255, 255, 0, 0],
        };
        assert_eq!(to_gray(&rgb).data, vec![255, 76]);
    }

    #[test]
    fn preview_crops_the_scaled_window() {
        // Full-res window (6, 9) 9x6 is (2, 3) 3x2 at a third of the size.
        let (w, h, px) = decode_gray(&png_of(
            preview_frame(&ramp(), &frame(6, 9, 9, 6, 0), false).unwrap(),
        ));
        assert_eq!((w, h), (3, 2));
        assert_eq!(px, vec![32, 33, 34, 42, 43, 44]);
    }

    #[test]
    fn preview_window_past_the_edge_is_clamped() {
        let (w, h, _) = decode_gray(&png_of(
            preview_frame(&ramp(), &frame(27, 27, 30, 30, 0), false).unwrap(),
        ));
        assert_eq!((w, h), (1, 1));
    }

    #[test]
    fn preview_is_rotated() {
        // A 3x1 strip turned a quarter clockwise becomes 1x3.
        let (w, h, px) = decode_gray(&png_of(
            preview_frame(&ramp(), &frame(0, 0, 9, 3, 1), false).unwrap(),
        ));
        assert_eq!((w, h), (1, 3));
        assert_eq!(px, vec![0, 1, 2]);
    }

    #[test]
    fn crop_finds_content() {
        let mut img = white(100, 200);
        for y in 50..150 {
            for x in 20..80 {
                let i = (y * 100 + x) * 3;
                img.data[i..i + 3].copy_from_slice(&[0, 0, 0]);
            }
        }
        let c = detect_crop(&img);
        assert!((c.x0 - 0.185).abs() < 1e-9 && (c.x1 - 0.815).abs() < 1e-9);
        assert!((c.y0 - 0.235).abs() < 1e-9 && (c.y1 - 0.765).abs() < 1e-9);
    }

    #[test]
    fn crop_blank_page_is_full() {
        assert_eq!(detect_crop(&white(10, 10)), CropBox::FULL);
    }

    #[test]
    fn invert_white_becomes_dark_and_black_light() {
        let mut img = Rgb {
            w: 2,
            h: 1,
            data: vec![255, 255, 255, 0, 0, 0],
        };
        invert(&mut img);
        assert_eq!(&img.data[..3], &[24, 24, 24]);
        assert_eq!(&img.data[3..], &[230, 230, 230]);
    }

    #[test]
    fn rotate_quarter_turns() {
        // 2x1 image: [A B] → 90° cw → column [A; B]
        let img = Rgb {
            w: 2,
            h: 1,
            data: vec![1, 1, 1, 2, 2, 2],
        };
        let r1 = rotate(img.clone(), 1);
        assert_eq!((r1.w, r1.h), (1, 2));
        assert_eq!(r1.data, vec![1, 1, 1, 2, 2, 2]);
        let r2 = rotate(img.clone(), 2);
        assert_eq!(r2.data, vec![2, 2, 2, 1, 1, 1]);
        let r3 = rotate(img.clone(), 3);
        assert_eq!((r3.w, r3.h), (1, 2));
        assert_eq!(r3.data, vec![2, 2, 2, 1, 1, 1]);
        let r4 = rotate(rotate(r3, 1), 0);
        assert_eq!(r4.data, img.data);
    }

    #[test]
    fn png_roundtrip_header() {
        let png = encode_png(&white(3, 2)).unwrap();
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    }

    #[test]
    fn frame_key_dpi_quantised() {
        let r = PxRect {
            x: 0,
            y: 0,
            w: 1,
            h: 1,
        };
        assert_eq!(
            FrameKey::new(1, 0, 96.00001, r, false, 0),
            FrameKey::new(1, 0, 96.0, r, false, 4)
        );
    }
}
