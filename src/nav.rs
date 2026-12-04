//! Document navigation data: outline (bookmarks) and link annotations.
//!
//! Poppler's CLIs only report page numbers for outline items and links, so
//! destinations are read with `lopdf` (pure Rust) to get exact coordinates.
//! Extraction only ever reads validated snapshots and runs off the UI thread.

use anyhow::{Context, Result, anyhow};
use lopdf::{Dictionary, Document, Object, ObjectId};
use std::collections::{HashMap, HashSet};
use std::path::Path;

/// A point inside a page in PDF points, top-down, in the page *as displayed*
/// with its `/Rotate` applied (the orientation `pdfinfo` sizes and `pdftoppm`
/// renders use): `(0, 0)` is the top-left of the visible (crop) box. The
/// viewer's own rotation (`r`) is applied later by `View`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Dest {
    /// 0-based page index.
    pub page: usize,
    /// Points from the left edge; `None` keeps the horizontal pan.
    pub x: Option<f64>,
    /// Points from the top edge; `None` means the top of the page.
    pub y: Option<f64>,
}

/// Rectangle in the same space as [`Dest`] (`x0 < x1`, `y0 < y1`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PtRect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutlineItem {
    pub title: String,
    pub depth: u8,
    pub dest: Option<Dest>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LinkTarget {
    Internal(Dest),
    Uri(String),
    /// GoToR, Launch, JavaScript, …: shown, but following explains why not.
    Unsupported(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub rect: PtRect,
    pub target: LinkTarget,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NavData {
    /// Pre-order (document order), flattened; nesting is in `depth`.
    pub outline: Vec<OutlineItem>,
    /// Links per page (0-based index).
    pub links: Vec<Vec<Link>>,
}

impl NavData {
    pub fn has_links(&self) -> bool {
        self.links.iter().any(|l| !l.is_empty())
    }
}

pub trait NavSource: Send + Sync {
    fn extract(&self, path: &Path) -> Result<NavData>;
}

/// `lopdf`-backed extraction.
pub struct Lopdf;

impl NavSource for Lopdf {
    fn extract(&self, path: &Path) -> Result<NavData> {
        let doc = Document::load(path).with_context(|| format!("parsing {}", path.display()))?;
        Extractor::new(&doc).run()
    }
}

const MAX_DEPTH: u8 = 32;
const MAX_ITEMS: usize = 100_000;

struct PageInfo {
    /// Visible box (CropBox, else MediaBox) in PDF user space.
    left: f64,
    top: f64,
    w: f64,
    h: f64,
    /// `/Rotate` in quarter turns clockwise.
    rot: u8,
}

impl PageInfo {
    /// PDF user space → top-down displayed space; either coordinate may be
    /// unknown, which stays unknown wherever it ends up after rotation.
    fn map(&self, x: Option<f64>, y: Option<f64>) -> (Option<f64>, Option<f64>) {
        let x = x.map(|x| (x - self.left).clamp(0.0, self.w));
        let y = y.map(|y| (self.top - y).clamp(0.0, self.h));
        match self.rot {
            1 => (y.map(|y| self.h - y), x),
            2 => (x.map(|x| self.w - x), y.map(|y| self.h - y)),
            3 => (y, x.map(|x| self.w - x)),
            _ => (x, y),
        }
    }

    fn map_rect(&self, r: [f64; 4]) -> PtRect {
        let (ax, ay) = self.map(Some(r[0]), Some(r[1]));
        let (bx, by) = self.map(Some(r[2]), Some(r[3]));
        let (ax, ay, bx, by) = (
            ax.unwrap_or(0.0),
            ay.unwrap_or(0.0),
            bx.unwrap_or(0.0),
            by.unwrap_or(0.0),
        );
        PtRect {
            x0: ax.min(bx),
            y0: ay.min(by),
            x1: ax.max(bx),
            y1: ay.max(by),
        }
    }
}

struct Extractor<'a> {
    doc: &'a Document,
    page_index: HashMap<ObjectId, usize>,
    pages: Vec<(ObjectId, PageInfo)>,
    names: HashMap<Vec<u8>, Object>,
}

impl<'a> Extractor<'a> {
    fn new(doc: &'a Document) -> Self {
        let mut page_index = HashMap::new();
        let mut pages = Vec::new();
        for (i, (_, &id)) in doc.get_pages().iter().enumerate() {
            page_index.insert(id, i);
            let info = page_info(doc, id);
            pages.push((id, info));
        }
        let mut ex = Extractor {
            doc,
            page_index,
            pages,
            names: HashMap::new(),
        };
        ex.collect_names();
        ex
    }

    fn run(&self) -> Result<NavData> {
        let outline = self.outline();
        let links = self
            .pages
            .iter()
            .map(|(id, info)| self.page_links(*id, info))
            .collect();
        Ok(NavData { outline, links })
    }

    // ---- objects -------------------------------------------------------

    fn deref<'o>(&'o self, obj: &'o Object) -> &'o Object {
        self.doc
            .dereference(obj)
            .map(|(_, o)| o)
            .unwrap_or(&Object::Null)
    }

    fn dict<'o>(&'o self, obj: &'o Object) -> Option<&'o Dictionary> {
        self.deref(obj).as_dict().ok()
    }

    fn get<'o>(&'o self, d: &'o Dictionary, key: &[u8]) -> Option<&'o Object> {
        d.get(key).ok().map(|o| self.deref(o))
    }

    // ---- named destinations ---------------------------------------------

    fn collect_names(&mut self) {
        let Ok(catalog) = self.doc.catalog() else {
            return;
        };
        let mut names = HashMap::new();
        // PDF 1.2+: /Root /Names /Dests name tree.
        if let Some(tree) = self
            .get(catalog, b"Names")
            .and_then(|o| o.as_dict().ok())
            .and_then(|n| self.get(n, b"Dests"))
        {
            let mut seen = HashSet::new();
            self.walk_name_tree(tree, &mut names, &mut seen, 0);
        }
        // PDF 1.1: /Root /Dests dictionary of name → dest.
        if let Some(d) = self.get(catalog, b"Dests").and_then(|o| o.as_dict().ok()) {
            for (k, v) in d.iter() {
                names
                    .entry(k.clone())
                    .or_insert_with(|| self.deref(v).clone());
            }
        }
        self.names = names;
    }

    fn walk_name_tree(
        &self,
        node: &Object,
        out: &mut HashMap<Vec<u8>, Object>,
        seen: &mut HashSet<ObjectId>,
        depth: u8,
    ) {
        if depth > MAX_DEPTH || out.len() > MAX_ITEMS {
            return;
        }
        let Ok(d) = node.as_dict() else { return };
        if let Some(Object::Array(pairs)) = self.get(d, b"Names") {
            for [k, v] in pairs.as_chunks::<2>().0 {
                if let Ok(key) = self.deref(k).as_str() {
                    out.insert(key.to_vec(), self.deref(v).clone());
                }
            }
        }
        if let Some(Object::Array(kids)) = self.get(d, b"Kids") {
            for kid in kids {
                if let Object::Reference(id) = kid
                    && !seen.insert(*id)
                {
                    continue;
                }
                self.walk_name_tree(self.deref(kid), out, seen, depth + 1);
            }
        }
    }

    // ---- destinations ----------------------------------------------------

    /// Resolve a destination object: explicit array, name/string, or `<< /D … >>`.
    fn dest(&self, obj: &Object, depth: u8) -> Option<Dest> {
        if depth > 4 {
            return None;
        }
        match self.deref(obj) {
            Object::Array(a) => self.explicit_dest(a),
            Object::Name(n) | Object::String(n, _) => {
                self.names.get(n).and_then(|v| self.dest(v, depth + 1))
            }
            Object::Dictionary(d) => d.get(b"D").ok().and_then(|o| self.dest(o, depth + 1)),
            _ => None,
        }
    }

    fn explicit_dest(&self, a: &[Object]) -> Option<Dest> {
        let page = match a.first()? {
            Object::Reference(id) => *self.page_index.get(id)?,
            // Integers are only valid for remote destinations, but be lenient.
            Object::Integer(i) => usize::try_from(*i).ok().filter(|&p| p < self.pages.len())?,
            _ => return None,
        };
        let info = &self.pages[page].1;
        let num = |i: usize| a.get(i).and_then(|o| number(self.deref(o)));
        let kind = a
            .get(1)
            .and_then(|o| self.deref(o).as_name().ok())
            .unwrap_or(b"Fit");
        let (x, y) = match kind {
            b"XYZ" => (num(2), num(3)),
            b"FitH" | b"FitBH" => (None, num(2)),
            b"FitV" | b"FitBV" => (num(2), None),
            b"FitR" => (num(2), num(5)),
            _ => (None, None),
        };
        let (x, y) = info.map(x, y);
        Some(Dest { page, x, y })
    }

    /// An action dictionary → link target.
    fn action(&self, a: &Dictionary) -> Option<LinkTarget> {
        let kind = self.get(a, b"S").and_then(|o| o.as_name().ok())?;
        Some(match kind {
            b"GoTo" => LinkTarget::Internal(self.dest(a.get(b"D").ok()?, 0)?),
            b"URI" => {
                let uri = self.get(a, b"URI").and_then(|o| o.as_str().ok())?;
                LinkTarget::Uri(String::from_utf8_lossy(uri).trim().to_string())
            }
            b"GoToR" | b"GoToE" => LinkTarget::Unsupported("other-file"),
            b"Launch" => LinkTarget::Unsupported("launch"),
            b"JavaScript" => LinkTarget::Unsupported("JavaScript"),
            b"Named" => LinkTarget::Unsupported("named-action"),
            _ => LinkTarget::Unsupported("unknown"),
        })
    }

    fn target(&self, d: &Dictionary) -> Option<LinkTarget> {
        if let Ok(dest) = d.get(b"Dest") {
            return self.dest(dest, 0).map(LinkTarget::Internal);
        }
        self.get(d, b"A")
            .and_then(|o| o.as_dict().ok())
            .and_then(|a| self.action(a))
    }

    // ---- outline ---------------------------------------------------------

    fn outline(&self) -> Vec<OutlineItem> {
        let mut out = Vec::new();
        let Ok(catalog) = self.doc.catalog() else {
            return out;
        };
        let Some(root) = self
            .get(catalog, b"Outlines")
            .and_then(|o| o.as_dict().ok())
        else {
            return out;
        };
        let mut seen = HashSet::new();
        if let Ok(first) = root.get(b"First") {
            self.outline_level(first, 0, &mut seen, &mut out);
        }
        out
    }

    fn outline_level(
        &self,
        first: &Object,
        depth: u8,
        seen: &mut HashSet<ObjectId>,
        out: &mut Vec<OutlineItem>,
    ) {
        if depth > MAX_DEPTH {
            return;
        }
        let mut cur = Some(first);
        while let Some(obj) = cur {
            if out.len() >= MAX_ITEMS {
                return;
            }
            if let Object::Reference(id) = obj
                && !seen.insert(*id)
            {
                return; // cycle
            }
            let Some(item) = self.dict(obj) else { return };
            let title = self
                .get(item, b"Title")
                .and_then(|o| o.as_str().ok())
                .map(decode_text)
                .unwrap_or_default();
            let dest = match self.target(item) {
                Some(LinkTarget::Internal(d)) => Some(d),
                _ => None,
            };
            out.push(OutlineItem { title, depth, dest });
            if let Ok(child) = item.get(b"First") {
                self.outline_level(child, depth + 1, seen, out);
            }
            cur = item.get(b"Next").ok();
        }
    }

    // ---- links -----------------------------------------------------------

    fn page_links(&self, page: ObjectId, info: &PageInfo) -> Vec<Link> {
        let mut out = Vec::new();
        let Ok(pd) = self.doc.get_dictionary(page) else {
            return out;
        };
        let Some(Object::Array(annots)) = self.get(pd, b"Annots") else {
            return out;
        };
        for a in annots {
            let Some(ad) = self.dict(a) else { continue };
            if self.get(ad, b"Subtype").and_then(|o| o.as_name().ok()) != Some(b"Link") {
                continue;
            }
            let Some(rect) = self.get(ad, b"Rect").and_then(|o| self.rect(o)) else {
                continue;
            };
            let Some(target) = self.target(ad) else {
                continue;
            };
            out.push(Link {
                rect: info.map_rect(rect),
                target,
            });
        }
        out
    }

    /// Normalised `[llx, lly, urx, ury]`.
    fn rect(&self, o: &Object) -> Option<[f64; 4]> {
        let a = o.as_array().ok()?;
        if a.len() != 4 {
            return None;
        }
        let v: Vec<f64> = a.iter().filter_map(|o| number(self.deref(o))).collect();
        if v.len() != 4 {
            return None;
        }
        Some([
            v[0].min(v[2]),
            v[1].min(v[3]),
            v[0].max(v[2]),
            v[1].max(v[3]),
        ])
    }
}

/// Look up an inheritable page attribute through `/Parent`.
fn inherited<'d>(doc: &'d Document, page: ObjectId, key: &[u8]) -> Option<&'d Object> {
    let mut id = page;
    for _ in 0..MAX_DEPTH {
        let d = doc.get_dictionary(id).ok()?;
        if let Ok(o) = d.get(key) {
            return doc.dereference(o).ok().map(|(_, o)| o);
        }
        id = d.get(b"Parent").ok()?.as_reference().ok()?;
    }
    None
}

/// CropBox (else MediaBox) and /Rotate, inherited through `/Parent`.
fn page_info(doc: &Document, page: ObjectId) -> PageInfo {
    let rect = |key: &[u8]| -> Option<[f64; 4]> {
        let v: Vec<f64> = inherited(doc, page, key)?
            .as_array()
            .ok()?
            .iter()
            .filter_map(|o| doc.dereference(o).ok().and_then(|(_, o)| number(o)))
            .collect();
        (v.len() == 4).then(|| {
            [
                v[0].min(v[2]),
                v[1].min(v[3]),
                v[0].max(v[2]),
                v[1].max(v[3]),
            ]
        })
    };
    let b = rect(b"CropBox")
        .or_else(|| rect(b"MediaBox"))
        .unwrap_or([0.0, 0.0, 612.0, 792.0]);
    let rot = inherited(doc, page, b"Rotate")
        .and_then(number)
        .map(|r| ((r as i64).rem_euclid(360) / 90) as u8)
        .unwrap_or(0);
    PageInfo {
        left: b[0],
        top: b[3],
        w: b[2] - b[0],
        h: b[3] - b[1],
        rot,
    }
}

fn number(o: &Object) -> Option<f64> {
    match o {
        Object::Integer(i) => Some(*i as f64),
        Object::Real(r) => Some(*r as f64),
        _ => None,
    }
}

/// PDF text string: UTF-16BE with BOM, UTF-8 with BOM, else PDFDocEncoding
/// (Latin-1 is close enough for titles). Control characters are dropped.
pub fn decode_text(b: &[u8]) -> String {
    let s = if let Some(rest) = b.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        String::from_utf16_lossy(&units)
    } else if let Some(rest) = b.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(rest).into_owned()
    } else {
        b.iter().map(|&c| c as char).collect()
    };
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string()
}

/// Run `extract` on `path`, turning panics into errors. Use on worker threads.
pub fn extract_isolated(src: &dyn NavSource, path: &Path) -> Result<NavData> {
    crate::term::catch_quietly(|| src.extract(path))
        .map_err(|m| anyhow!("PDF parser panicked: {m}"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fixture() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nav.pdf")
    }

    fn nav() -> NavData {
        Lopdf.extract(&fixture()).expect("fixture parses")
    }

    #[test]
    fn outline_titles_depths_pages() {
        let o = nav().outline;
        let got: Vec<(&str, u8, usize)> = o
            .iter()
            .map(|i| (i.title.as_str(), i.depth, i.dest.unwrap().page))
            .collect();
        assert_eq!(
            got,
            vec![
                ("Introduction", 0, 0),
                ("Method", 0, 1),
                ("Details", 1, 1),
                ("Deep", 2, 1),
                ("Wide", 0, 2),
            ]
        );
    }

    #[test]
    fn outline_dests_have_exact_y() {
        let o = nav().outline;
        let y = |i: usize| o[i].dest.unwrap().y.expect("XYZ dest has a top");
        // Sections near the top of the page, "Details" pushed far down by \vspace.
        assert!(y(0) > 50.0 && y(0) < 200.0, "intro y = {}", y(0));
        assert!(y(1) > 50.0 && y(1) < 200.0, "method y = {}", y(1));
        assert!(
            y(2) > y(1) + 300.0,
            "details y = {} vs method {}",
            y(2),
            y(1)
        );
        assert!(y(3) > y(2), "deep below details");
    }

    #[test]
    fn links_on_first_page() {
        let n = nav();
        assert_eq!(n.links.len(), 4);
        let p0 = &n.links[0];
        let internal: Vec<usize> = p0
            .iter()
            .filter_map(|l| match l.target {
                LinkTarget::Internal(d) => Some(d.page),
                _ => None,
            })
            .collect();
        // \ref{sec:method} → page 2, \cite{knuth} → bibliography on page 4.
        assert_eq!(internal, vec![1, 3]);
        let uris: Vec<&str> = p0
            .iter()
            .filter_map(|l| match &l.target {
                LinkTarget::Uri(u) => Some(u.as_str()),
                _ => None,
            })
            .collect();
        assert!(uris.contains(&"https://example.com/a"));
        assert!(!uris.iter().any(|u| u.starts_with("file:")));
        // hyperref turns file: hrefs into GoToR actions: shown but not followable.
        assert!(
            p0.iter()
                .any(|l| l.target == LinkTarget::Unsupported("other-file"))
        );
        let wrapped = uris.iter().filter(|u| u.contains("must/wrap")).count();
        assert!(wrapped >= 2, "wrapped URL split into pieces, got {wrapped}");
        for l in p0 {
            let r = l.rect;
            assert!(r.x0 < r.x1 && r.y0 < r.y1 && r.y1 < 792.0 && r.x0 >= 0.0);
        }
    }

    #[test]
    fn backlink_and_landscape_link() {
        let n = nav();
        assert!(
            n.links[1]
                .iter()
                .any(|l| matches!(l.target, LinkTarget::Internal(d) if d.page == 0))
        );
        assert!(
            n.links[2]
                .iter()
                .any(|l| matches!(l.target, LinkTarget::Internal(d) if d.page == 1))
        );
        assert!(n.has_links());
    }

    #[test]
    fn rotate_maps_into_displayed_space() {
        let info = PageInfo {
            left: 0.0,
            top: 792.0,
            w: 612.0,
            h: 792.0,
            rot: 1,
        };
        // PDF top-left corner (0, 792) → displayed top-right of a 792-wide page.
        assert_eq!(info.map(Some(0.0), Some(792.0)), (Some(792.0), Some(0.0)));
        // Unknown y stays unknown, but moves to the x axis.
        assert_eq!(info.map(Some(10.0), None), (None, Some(10.0)));
        let r = info.map_rect([0.0, 692.0, 100.0, 792.0]);
        assert_eq!((r.x0, r.y0, r.x1, r.y1), (692.0, 0.0, 792.0, 100.0));
    }

    #[test]
    fn landscape_page_links_are_in_displayed_space() {
        // Page 3 has /Rotate 90: displayed 792 wide × 612 tall.
        for l in &nav().links[2] {
            assert!(l.rect.x1 <= 792.0 && l.rect.y1 <= 612.0, "{:?}", l.rect);
        }
        let wide = nav().outline[4].dest.unwrap();
        assert!(wide.y.is_some_and(|y| y < 612.0));
    }

    #[test]
    fn truncated_file_is_error_not_panic() {
        let bytes = std::fs::read(fixture()).unwrap();
        let dir = std::env::temp_dir().join(format!("pappy-nav-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for frac in [0.1, 0.5, 0.9] {
            let p = dir.join(format!("t{frac}.pdf"));
            std::fs::write(&p, &bytes[..(bytes.len() as f64 * frac) as usize]).unwrap();
            // Either a clean error or partial data is fine; a panic is not.
            let _ = extract_isolated(&Lopdf, &p);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn text_decoding() {
        assert_eq!(decode_text(b"Intro"), "Intro");
        assert_eq!(decode_text(&[0xFE, 0xFF, 0x00, b'A', 0x03, 0xB1]), "Aα");
        assert_eq!(decode_text(b"a\x01b"), "a b");
    }
}
