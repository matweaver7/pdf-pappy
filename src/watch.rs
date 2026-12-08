//! Document loading, snapshotting and live reload.
//!
//! Every valid version of the PDF is copied to a private snapshot (APFS makes
//! this a near-free clone) and all rendering reads the snapshot. So latexmk can
//! rewrite the real file at any time without a render ever seeing a
//! half-written document.

use crate::pdf::{PageSize, Rasterizer};
use anyhow::{Context, Result, bail};
use notify::RecursiveMode;
use notify_debouncer_mini::{DebounceEventResult, DebouncedEventBatch, new_debouncer};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct Document {
    pub generation: u64,
    pub snapshot: PathBuf,
    pub pages: Vec<PageSize>,
    pub fingerprint: Fingerprint,
}

/// Identity of a file version. Used to ignore watcher events that don't
/// correspond to a real change — notably the ones macOS emits when *we* clone
/// the file for a snapshot, which would otherwise cause an endless reload loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fingerprint {
    ino: u64,
    len: u64,
    mtime_ns: i128,
}

impl Fingerprint {
    pub fn of(path: &Path) -> Option<Fingerprint> {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(path).ok()?;
        Some(Fingerprint {
            ino: m.ino(),
            len: m.len(),
            mtime_ns: m.mtime() as i128 * 1_000_000_000 + m.mtime_nsec() as i128,
        })
    }
}

pub enum DocEvent {
    Loaded(Document),
    Failed(String),
}

pub struct Snapshots {
    dir: PathBuf,
    next_gen: AtomicU64,
}

impl Snapshots {
    pub fn new() -> Result<Self> {
        let dir = std::env::temp_dir().join(format!("pappy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        Ok(Snapshots {
            dir,
            next_gen: AtomicU64::new(1),
        })
    }

    /// Snapshot `src`, validate it, and parse page metadata.
    pub fn load(&self, src: &Path, raster: &dyn Rasterizer) -> Result<Document> {
        let generation = self.next_gen.fetch_add(1, Ordering::SeqCst);
        let snapshot = self.dir.join(format!("gen-{generation}.pdf"));
        // Fingerprint *before* copying: if the file changes mid-copy, the next
        // event will see a different fingerprint and reload again.
        let fingerprint = Fingerprint::of(src).unwrap_or_default();
        let result = (|| {
            std::fs::copy(src, &snapshot).with_context(|| format!("reading {}", src.display()))?;
            if !has_eof_marker(&snapshot)? {
                bail!("incomplete PDF (no %%EOF)");
            }
            let pages = raster.pages(&snapshot)?;
            Ok(Document {
                generation,
                snapshot: snapshot.clone(),
                pages,
                fingerprint,
            })
        })();
        match &result {
            Ok(_) => {
                // Keep the two previous generations: in-flight renders may still read them.
                if generation > 3 {
                    let _ =
                        std::fs::remove_file(self.dir.join(format!("gen-{}.pdf", generation - 3)));
                }
            }
            Err(_) => {
                let _ = std::fs::remove_file(&snapshot);
            }
        }
        result
    }
}

impl Snapshots {
    /// Remove all snapshots. Called explicitly on exit because the loader
    /// thread holds an `Arc` for the life of the process.
    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A complete PDF ends with `%%EOF` (possibly followed by whitespace or a
/// little junk). Partially written files almost never do.
pub fn has_eof_marker(path: &Path) -> Result<bool> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let tail = len.min(2048);
    f.seek(SeekFrom::Start(len - tail))?;
    let mut buf = Vec::with_capacity(tail as usize);
    f.read_to_end(&mut buf)?;
    Ok(buf.windows(5).any(|w| w == b"%%EOF"))
}

/// Retry schedule after a change: the first attempt happens after the
/// debounce; if the file is still incomplete we back off a few times.
const RETRIES: [u64; 4] = [0, 150, 300, 600];

/// Background loader. Reload requests come from the file watcher or from the
/// user (`r`); results go back to the main loop on `out`.
pub struct Loader {
    /// `true` = forced (user pressed `r`), `false` = from the watcher.
    req: Sender<bool>,
    _debouncer: Option<notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>>,
}

impl Loader {
    pub fn spawn(
        path: PathBuf,
        snaps: Arc<Snapshots>,
        raster: Arc<dyn Rasterizer>,
        watch: bool,
        initial: Fingerprint,
        out: Sender<DocEvent>,
    ) -> Result<Loader> {
        let (req_tx, req_rx) = channel::<bool>();
        let debouncer = if watch {
            Some(watch_file(&path, req_tx.clone())?)
        } else {
            None
        };
        std::thread::Builder::new()
            .name("loader".into())
            .spawn(move || loader_thread(path, snaps, raster, initial, req_rx, out))?;
        Ok(Loader {
            req: req_tx,
            _debouncer: debouncer,
        })
    }

    pub fn reload(&self) {
        let _ = self.req.send(true);
    }
}

fn loader_thread(
    path: PathBuf,
    snaps: Arc<Snapshots>,
    raster: Arc<dyn Rasterizer>,
    mut last: Fingerprint,
    req: Receiver<bool>,
    out: Sender<DocEvent>,
) {
    while let Ok(mut force) = req.recv() {
        while let Ok(f) = req.try_recv() {
            force |= f;
        }
        let current = Fingerprint::of(&path);
        if !force && current == Some(last) {
            crate::trace!("watch: unchanged, skipping");
            continue;
        }
        let mut last_err = String::new();
        let mut loaded = None;
        'attempts: for delay in RETRIES {
            // Wait out the back-off, but restart the schedule if another
            // change arrives (latexmk often writes in several bursts).
            if delay > 0 {
                match req.recv_timeout(Duration::from_millis(delay)) {
                    Ok(_) => while req.try_recv().is_ok() {},
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            }
            while req.try_recv().is_ok() {}
            crate::trace!("load attempt (delay {delay})");
            match snaps.load(&path, &*raster) {
                Ok(doc) => {
                    last = doc.fingerprint;
                    loaded = Some(doc);
                    break 'attempts;
                }
                Err(e) => last_err = format!("{e:#}"),
            }
        }
        let ev = match loaded {
            Some(doc) => DocEvent::Loaded(doc),
            None => {
                // Don't retry this same broken version on spurious events;
                // the next real write changes the fingerprint.
                if let Some(fp) = Fingerprint::of(&path) {
                    last = fp;
                }
                DocEvent::Failed(last_err)
            }
        };
        if out.send(ev).is_err() {
            return;
        }
    }
}

fn watch_file(
    path: &Path,
    req: Sender<bool>,
) -> Result<notify_debouncer_mini::Debouncer<notify::RecommendedWatcher>> {
    let abs =
        std::fs::canonicalize(path).with_context(|| format!("resolving {}", path.display()))?;
    let dir = abs
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("/"));
    let name = abs
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    let mut debouncer = new_debouncer(
        Duration::from_millis(150),
        move |res: DebounceEventResult| {
            crate::trace!("watch: {res:?}");
            let hit = match res {
                Ok(DebouncedEventBatch::Events(evs)) => evs
                    .iter()
                    .any(|e| e.path.file_name() == Some(name.as_os_str())),
                Ok(_) => true, // rescan: be safe and reload
                Err(_) => false,
            };
            if hit {
                let _ = req.send(false);
            }
        },
    )?;
    // Watch the directory, not the file: latexmk/atomic writers replace the
    // inode, which would silently orphan a file-level watch.
    debouncer
        .watcher()
        .watch(&dir, RecursiveMode::NonRecursive)?;
    Ok(debouncer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eof_marker() {
        let dir = std::env::temp_dir().join(format!("pappy-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.pdf");
        std::fs::write(&p, b"%PDF-1.4\n...stuff...\n%%EOF\n").unwrap();
        assert!(has_eof_marker(&p).unwrap());
        std::fs::write(&p, b"%PDF-1.4\n...stuff...").unwrap();
        assert!(!has_eof_marker(&p).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
