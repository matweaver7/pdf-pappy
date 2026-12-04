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

#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    Frame {
        key: FrameKey,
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
        png: Result<Arc<Vec<u8>>>,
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
            .map(|_| {
                let shared = shared.clone();
                let raster = raster.clone();
                let nav = nav.clone();
                let tx = tx.clone();
                std::thread::spawn(move || {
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
                })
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
        Job::Frame { key, path } => {
            let png = raster
                .render(&path, key.page + 1, key.dpi(), Some(key.window))
                .and_then(|rgb| {
                    let mut rgb = rotate(rgb, key.rotation);
                    if key.invert {
                        invert(&mut rgb);
                    }
                    encode_png(&rgb)
                })
                .map(Arc::new);
            Done::Frame { key, png }
        }
        Job::Crop {
            generation,
            page,
            path,
        } => {
            let crop = raster
                .render(&path, page + 1, CROP_DPI, None)
                .map(|rgb| detect_crop(&rgb));
            Done::Crop {
                generation,
                page,
                crop,
            }
        }
        Job::Nav { generation, path } => Done::Nav {
            generation,
            nav: crate::nav::extract_isolated(nav, &path),
        },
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

pub fn encode_png(rgb: &Rgb) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(rgb.data.len() / 4);
    {
        let mut enc = png::Encoder::new(&mut out, rgb.w, rgb.h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.set_compression(png::Compression::Fast);
        let mut w = enc.write_header()?;
        w.write_image_data(&rgb.data)?;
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
