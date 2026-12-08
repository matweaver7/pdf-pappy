#[macro_use]
mod debug;
mod app;
mod diacritics;
mod env;
mod graphics;
mod hints;
mod jumps;
mod keys;
mod nav;
mod outline;
mod pdf;
mod render;
mod reply;
mod term;
mod view;
mod watch;

use anyhow::{Context, Result, bail};
use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Terminal PDF viewer for iTerm2, kitty and Ghostty (inline images), built to work inside tmux.
#[derive(Parser, Debug)]
#[command(version)]
struct Cli {
    /// PDF file to open
    file: PathBuf,
    /// Start at page N (1-based)
    #[arg(short, long, default_value_t = 1)]
    page: usize,
    /// Force a fixed base render DPI instead of fitting to the pane
    #[arg(long)]
    dpi: Option<f64>,
    /// Disable live reload on file changes
    #[arg(long)]
    no_watch: bool,
    /// Cell size in device pixels, e.g. 16x34 (overrides detection)
    #[arg(long, value_parser = parse_cell)]
    cell_size: Option<(f64, f64)>,
    /// Device-pixel multiplier (2 for Retina when the terminal reports points)
    #[arg(long)]
    hidpi: Option<f64>,
    /// Start with colour inversion on
    #[arg(long)]
    invert: bool,
    /// Start with margin auto-crop on
    #[arg(long)]
    crop: bool,
    /// Scroll distance per h/j/k/l press, as a fraction of the visible area
    #[arg(long, default_value_t = keys::DEFAULT_PAN)]
    pan_step: f64,
    /// Send each image as a single OSC 1337 File= sequence (iTerm2 < 3.5)
    #[arg(long)]
    no_multipart: bool,
    /// Image protocol (detected from the terminal when omitted)
    #[arg(long, value_enum)]
    protocol: Option<graphics::Protocol>,
    /// Send images through the terminal connection instead of as temp files
    /// (kitty protocol; automatic over ssh or when the terminal can't read them)
    #[arg(long)]
    inline: bool,
}

fn parse_cell(s: &str) -> Result<(f64, f64), String> {
    let (w, h) = s.split_once(['x', 'X']).ok_or("expected WxH, e.g. 16x34")?;
    let w: f64 = w.trim().parse().map_err(|_| "bad width")?;
    let h: f64 = h.trim().parse().map_err(|_| "bad height")?;
    if w <= 0.0 || h <= 0.0 {
        return Err("cell size must be positive".into());
    }
    Ok((w, h))
}

fn main() {
    if let Err(e) = run() {
        term::restore();
        eprintln!("pappy: {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    debug::init();
    trace!("args: {cli:?}");
    if !cli.file.is_file() {
        bail!("{}: no such file", cli.file.display());
    }
    if let Some(d) = cli.dpi
        && !(1.0..=2400.0).contains(&d)
    {
        bail!("--dpi must be between 1 and 2400");
    }

    if !(cli.pan_step > 0.0 && cli.pan_step <= 1.0) {
        bail!("--pan-step must be in (0, 1]");
    }

    let tmux = env::in_tmux();
    let protocol = cli.protocol.unwrap_or_else(|| env::detect_protocol(tmux));
    let encoder = graphics::Encoder {
        protocol,
        tmux,
        multipart: !cli.no_multipart,
    };
    let warning = if tmux {
        env::passthrough_warning()
    } else {
        None
    };

    let raster: Arc<dyn pdf::Rasterizer> = Arc::new(pdf::Poppler::new()?);
    let snaps = Arc::new(watch::Snapshots::new()?);

    // Ctrl-C / SIGTERM / SIGHUP quit from anywhere, including a slow initial
    // load: the main loop checks `quit`, and the signal thread forces the
    // exit if it doesn't stop promptly.
    let quit = Arc::new(AtomicBool::new(false));
    {
        let snaps = snaps.clone();
        term::quit_on_signals(quit.clone(), move || {
            snaps.cleanup();
            graphics::remove_temp_files();
        })?;
    }
    let doc = {
        let _s = span!("initial load");
        snaps.load(&cli.file, &*raster)
    }
    .with_context(|| format!("opening {}", cli.file.display()))
    .inspect_err(|_| snaps.cleanup())?;

    let (doc_tx, doc_rx) = std::sync::mpsc::channel();
    let loader = watch::Loader::spawn(
        cli.file.clone(),
        snaps.clone(),
        raster.clone(),
        !cli.no_watch,
        doc.fingerprint,
        doc_tx,
    )?;

    let mut view = view::View::new(cli.page.saturating_sub(1).min(doc.pages.len() - 1));
    view.invert = cli.invert;
    view.crop = cli.crop;
    view.fixed_dpi = cli.dpi;

    let cfg = app::Config {
        file_name: cli
            .file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
        encoder,
        // Temp files need a kitty-protocol terminal that can see our /tmp.
        // Inside tmux the client might be remote too; App falls back to
        // inline if the terminal never reads the first file.
        transport: if protocol == graphics::Protocol::Kitty
            && !cli.inline
            && (tmux || !env::over_ssh())
        {
            app::Transport::File
        } else {
            app::Transport::Inline
        },
        cells: term::CellOverride {
            cell: cli.cell_size,
            hidpi: cli.hidpi,
            reports_points: protocol == graphics::Protocol::Iterm,
        },
        warning,
        pan_step: cli.pan_step,
    };

    term::set_teardown(encoder.teardown());
    let guard = term::Guard::enter()?;
    let nav: Arc<dyn nav::NavSource> = Arc::new(nav::Lopdf);
    let result =
        app::App::new(cfg, doc, view, raster, nav, loader, doc_rx, quit).and_then(|mut a| a.run());
    drop(guard);
    snaps.cleanup();
    if let Some(w) = warning {
        eprintln!("pappy: {w}");
    }
    result
}
