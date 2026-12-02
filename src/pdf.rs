//! PDF backend: page metadata and rasterization.
//!
//! `Rasterizer` hides the backend. The Poppler implementation spawns
//! `pdfinfo`/`pdftoppm`, so a malformed or half-written PDF can only crash a
//! child process, never the viewer.

use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Page size in PDF points, already adjusted for /Rotate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageSize {
    pub w: f64,
    pub h: f64,
}

/// Rectangle in rendered-page pixel coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PxRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// An 8-bit RGB raster.
#[derive(Debug, Clone)]
pub struct Rgb {
    pub w: u32,
    pub h: u32,
    pub data: Vec<u8>,
}

pub trait Rasterizer: Send + Sync {
    /// Page sizes for every page; fails if the document can't be parsed.
    fn pages(&self, path: &Path) -> Result<Vec<PageSize>>;
    /// Render a 1-based `page` at `dpi`, optionally cropping to `window`
    /// (in pixels of the full page rendered at `dpi`).
    fn render(&self, path: &Path, page: usize, dpi: f64, window: Option<PxRect>) -> Result<Rgb>;
}

pub struct Poppler {
    pub pdfinfo: PathBuf,
    pub pdftoppm: PathBuf,
}

impl Poppler {
    pub fn new() -> Result<Self> {
        Ok(Self {
            pdfinfo: which("pdfinfo")?,
            pdftoppm: which("pdftoppm")?,
        })
    }
}

fn which(bin: &str) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/opt/homebrew/bin".into(), "/usr/local/bin".into()])
        .map(|d| d.join(bin))
        .find(|p| p.is_file())
        .ok_or_else(|| anyhow!("`{bin}` not found — install Poppler: brew install poppler"))
}

impl Rasterizer for Poppler {
    fn pages(&self, path: &Path) -> Result<Vec<PageSize>> {
        let out = Command::new(&self.pdfinfo)
            .args(["-f", "1", "-l", "1000000"])
            .arg(path)
            .stdin(Stdio::null())
            .output()
            .context("running pdfinfo")?;
        if !out.status.success() {
            bail!("pdfinfo: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        parse_pdfinfo(&String::from_utf8_lossy(&out.stdout))
    }

    fn render(&self, path: &Path, page: usize, dpi: f64, window: Option<PxRect>) -> Result<Rgb> {
        let mut cmd = Command::new(&self.pdftoppm);
        let p = page.to_string();
        cmd.args(["-f", &p, "-l", &p, "-r", &format!("{dpi:.3}")]);
        cmd.args(["-aa", "yes", "-aaVector", "yes"]);
        if let Some(r) = window {
            cmd.args(["-x", &r.x.to_string(), "-y", &r.y.to_string()]);
            cmd.args(["-W", &r.w.to_string(), "-H", &r.h.to_string()]);
        }
        let out = cmd
            .arg(path)
            .stdin(Stdio::null())
            .output()
            .context("running pdftoppm")?;
        if !out.status.success() || out.stdout.is_empty() {
            bail!("pdftoppm: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        decode_ppm(&out.stdout)
    }
}

/// Parse `pdfinfo -f 1 -l N` output into rotated page sizes.
pub fn parse_pdfinfo(s: &str) -> Result<Vec<PageSize>> {
    let mut count = None;
    let mut sizes: Vec<PageSize> = Vec::new();
    let mut rots: Vec<i32> = Vec::new();
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("Pages:") {
            count = v.trim().parse::<usize>().ok();
        } else if let Some(rest) = line.strip_prefix("Page ") {
            // "   1 size:  612 x 792 pts (letter)" | "   1 rot:   0"
            let rest = rest.trim_start();
            let mut it = rest.splitn(2, char::is_whitespace);
            let _num = it.next();
            let tail = it.next().unwrap_or("").trim_start();
            if let Some(dims) = tail.strip_prefix("size:") {
                let parts: Vec<&str> = dims.split_whitespace().collect();
                if parts.len() >= 3 && parts[1] == "x" {
                    let w: f64 = parts[0].parse().context("page width")?;
                    let h: f64 = parts[2].parse().context("page height")?;
                    sizes.push(PageSize { w, h });
                }
            } else if let Some(r) = tail.strip_prefix("rot:") {
                rots.push(r.trim().parse().unwrap_or(0));
            }
        }
    }
    let count = count.ok_or_else(|| anyhow!("pdfinfo: no page count"))?;
    if count == 0 || sizes.len() != count {
        bail!("pdfinfo: expected {count} page sizes, got {}", sizes.len());
    }
    for (s, r) in sizes.iter_mut().zip(rots.iter()) {
        if r.rem_euclid(180) == 90 {
            std::mem::swap(&mut s.w, &mut s.h);
        }
    }
    Ok(sizes)
}

/// Decode a binary PPM (P6, maxval 255).
pub fn decode_ppm(buf: &[u8]) -> Result<Rgb> {
    let mut pos = 0;
    let mut fields = [0u32; 3];
    let magic = next_token(buf, &mut pos).ok_or_else(|| anyhow!("ppm: empty"))?;
    if magic != b"P6" {
        bail!("ppm: not P6");
    }
    for f in &mut fields {
        let t = next_token(buf, &mut pos).ok_or_else(|| anyhow!("ppm: truncated header"))?;
        *f = std::str::from_utf8(t)?.parse()?;
    }
    let [w, h, max] = fields;
    if max != 255 {
        bail!("ppm: maxval {max} unsupported");
    }
    pos += 1; // single whitespace after maxval
    let len = (w as usize) * (h as usize) * 3;
    let data = buf
        .get(pos..pos + len)
        .ok_or_else(|| anyhow!("ppm: truncated data"))?;
    Ok(Rgb {
        w,
        h,
        data: data.to_vec(),
    })
}

fn next_token<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    loop {
        while *pos < buf.len() && buf[*pos].is_ascii_whitespace() {
            *pos += 1;
        }
        if *pos < buf.len() && buf[*pos] == b'#' {
            while *pos < buf.len() && buf[*pos] != b'\n' {
                *pos += 1;
            }
            continue;
        }
        break;
    }
    let start = *pos;
    while *pos < buf.len() && !buf[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
    (start < *pos).then(|| &buf[start..*pos])
}

#[cfg(test)]
mod tests {
    use super::*;

    const INFO: &str = "Producer: x\nPages:           3\nPage    1 size:  612 x 792 pts (letter)\nPage    1 rot:   0\nPage    2 size:  595.276 x 841.89 pts (A4)\nPage    2 rot:   90\nPage    3 size:  100 x 200 pts\nPage    3 rot:   270\nFile size: 1\n";

    #[test]
    fn pdfinfo_parse_with_rotation() {
        let p = parse_pdfinfo(INFO).unwrap();
        assert_eq!(p.len(), 3);
        assert_eq!(p[0], PageSize { w: 612.0, h: 792.0 });
        assert_eq!(
            p[1],
            PageSize {
                w: 841.89,
                h: 595.276
            }
        );
        assert_eq!(p[2], PageSize { w: 200.0, h: 100.0 });
    }

    #[test]
    fn pdfinfo_rejects_mismatch() {
        assert!(parse_pdfinfo("Pages: 2\nPage    1 size:  1 x 1 pts\n").is_err());
        assert!(parse_pdfinfo("garbage").is_err());
    }

    #[test]
    fn ppm_decode() {
        let mut buf = b"P6\n# comment\n2 1\n255\n".to_vec();
        buf.extend_from_slice(&[1, 2, 3, 4, 5, 6]);
        let r = decode_ppm(&buf).unwrap();
        assert_eq!((r.w, r.h), (2, 1));
        assert_eq!(r.data, vec![1, 2, 3, 4, 5, 6]);
        assert!(decode_ppm(&buf[..buf.len() - 1]).is_err());
    }
}
