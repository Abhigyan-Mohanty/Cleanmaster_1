//! WizTree-style nested treemap for a character grid. Pure layout: no drawing in here.
use crate::engine::{name, show};
use crate::tree::Tree;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

pub const KINDS: [&str; 9] = ["folder", "video", "audio", "image", "archive", "code", "program", "document", "other"];
const FOLDER: usize = 0;
const OTHER: usize = 8;
const PROGRAM: usize = 6;
const EXT: [&str; 9] = ["", "mp4 mkv avi mov webm m4v wmv flv", "mp3 flac wav ogg opus m4a aac wma",
    "jpg jpeg png gif webp bmp tif tiff heic svg raw cr2 nef psd xcf",
    "zip gz xz zst bz2 7z rar tar tgz deb rpm iso img pack bin vz jar whl",
    "py js ts c cpp h rs go java html css json xml ipynb sqlite db csv npy npz h5 hdf5 parquet",
    "so exe dll appimage a o pyd node pak vpk ucas pck wasm", "pdf doc docx xls xlsx ppt pptx odt ods epub mobi txt md log", ""];
/// Entries drawn per folder; the rest share one tile.
pub const MOST: usize = 60;

#[derive(Clone, Debug)]
pub struct Tile {
    pub path: Option<PathBuf>,
    pub name: String,
    pub size: u64,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub depth: u32,
    pub kind: usize,
    /// The top-level entry it belongs to.
    pub owner: Option<PathBuf>,
}

pub struct Kid {
    pub path: PathBuf,
    pub size: u64,
    pub dir: Option<u32>,
}

pub fn kind(name: &OsStr) -> usize {
    let lower = name.as_bytes().to_ascii_lowercase();
    let mut parts = lower.split(|&b| b == b'.').skip(1).peekable();
    if parts.peek().is_none() {
        return OTHER;
    }
    let mut last = &b""[..];
    for p in parts {
        if p == b"so" {
            return PROGRAM;
        }
        last = p;
    }
    EXT.iter().position(|e| e.split(' ').any(|x| !x.is_empty() && x.as_bytes() == last)).unwrap_or(OTHER)
}

type Rect = (f64, f64, f64, f64);

/// Rectangles with areas proportional to `sizes` (largest first), kept as square as possible.
pub fn squarify(sizes: &[u64], mut x: f64, mut y: f64, mut w: f64, mut h: f64) -> Vec<Rect> {
    let (mut out, mut total, mut n) = (Vec::with_capacity(sizes.len()), sizes.iter().sum::<u64>() as f64, 0);
    while n < sizes.len() && w > 0.0 && h > 0.0 && total > 0.0 {
        let (side, scale) = (w.min(h), w * h / total);
        let (mut sum, mut low, mut high, mut best, mut end) = (0.0, f64::INFINITY, 0.0f64, f64::INFINITY, n);
        while end < sizes.len() {
            let a = sizes[end] as f64 * scale;
            let s = sum + a;
            let (lo, hi) = if a > 0.0 { (low.min(a), high.max(a)) } else { (low, high) };
            let worst = if s > 0.0 { (side * side * hi / (s * s)).max(s * s / (side * side * lo)) } else { 0.0 };
            if end > n && worst > best {
                break;
            }
            (sum, low, high, best) = (s, lo, hi, worst);
            end += 1;
        }
        let (thick, mut at) = (sum / side, 0.0);
        for &size in &sizes[n..end] {
            let length = if thick > 0.0 { size as f64 * scale / thick } else { 0.0 };
            out.push(if w >= h { (x, y + at, thick, length) } else { (x + at, y, length, thick) });
            at += length;
        }
        if w >= h {
            x += thick;
            w -= thick;
        } else {
            y += thick;
            h -= thick;
        }
        total -= sum / scale;
        n = end;
    }
    out
}

type Mix = [u64; 9];

fn most(mix: &Mix) -> Option<usize> {
    (0..9).filter(|&k| mix[k] > 0).max_by_key(|&k| (mix[k], Reverse(k)))
}

/// What each folder holds, by folder number.
pub struct Map {
    files: HashMap<u32, Vec<(PathBuf, u64)>>,
    kinds: HashMap<u32, Mix>,
}

impl Map {
    pub fn new(tree: &Tree) -> Map {
        let mut map = Map { files: HashMap::new(), kinds: HashMap::new() };
        for f in &tree.big {
            let Some(mut d) = f.path.parent().and_then(|p| tree.find(p)) else { continue };
            map.files.entry(d).or_default().push((f.path.clone(), f.size));
            let k = kind(name(&f.path));
            loop {
                map.kinds.entry(d).or_default()[k] += f.size; // what each folder above it mostly holds
                if d == 0 {
                    break;
                }
                d = tree.dirs[d as usize].parent;
            }
        }
        map
    }

    fn mostly(&self, d: u32) -> usize {
        self.kinds.get(&d).and_then(most).unwrap_or(FOLDER)
    }

    /// Entries, largest first, and the bytes in files too small to list.
    pub fn children(&self, tree: &Tree, d: u32) -> (Vec<Kid>, u64) {
        let node = &tree.dirs[d as usize];
        let base = tree.path(d);
        let mut kids: Vec<Kid> = node.kids.iter().map(|&k| {
            let kid = &tree.dirs[k as usize];
            Kid { path: base.join(OsStr::from_bytes(&kid.name)), size: kid.size, dir: Some(k) }
        }).collect();
        kids.extend(self.files.get(&d).into_iter().flatten().map(|(p, s)| Kid { path: p.clone(), size: *s, dir: None }));
        kids.sort_by(|a, b| b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path)));
        let rest = node.size.saturating_sub(kids.iter().map(|k| k.size).sum());
        (kids, rest)
    }

    pub fn layout(&self, tree: &Tree, d: u32, x: i32, y: i32, w: i32, h: i32) -> Vec<Tile> {
        let mut tiles = Vec::new();
        self.nest(tree, d, (x, y, w, h), 0, None, &mut tiles);
        tiles
    }

    fn nest(&self, tree: &Tree, d: u32, (x, y, w, h): (i32, i32, i32, i32), depth: u32, owner: Option<&Path>,
            tiles: &mut Vec<Tile>) {
        let (mut kids, mut rest) = self.children(tree, d);
        let mut mix = [0; 9];
        for k in kids.drain(MOST.min(kids.len())..) {
            rest += k.size;
            mix[k.dir.map_or_else(|| kind(name(&k.path)), |d| self.mostly(d))] += k.size;
        }
        let mut entries: Vec<(Option<Kid>, u64)> =
            kids.into_iter().filter(|k| k.size > 0).map(|k| { let s = k.size; (Some(k), s) }).collect();
        if rest > 0 {
            let at = entries.partition_point(|e| e.1 >= rest);
            entries.insert(at, (None, rest));
        }
        let sizes: Vec<u64> = entries.iter().map(|e| e.1).collect();
        // a character is about twice as tall as wide, so lay out with doubled height
        let rects = squarify(&sizes, x as f64, y as f64 * 2.0, w as f64, h as f64 * 2.0);
        let round = |v: f64| v.round_ties_even() as i32;
        for ((kid, size), (rx, ry, rw, rh)) in entries.into_iter().zip(rects) {
            let (x0, x1, y0, y1) = (round(rx), round(rx + rw), round(ry / 2.0), round((ry + rh) / 2.0));
            if x1 <= x0 || y1 <= y0 {
                continue;
            }
            let (tw, th) = (x1 - x0, y1 - y0);
            let mut tile = Tile { path: None, name: "smaller files".into(), size, x: x0, y: y0, w: tw, h: th, depth,
                                  kind: most(&mix).unwrap_or(OTHER), owner: owner.map(Path::to_path_buf) };
            let Some(Kid { path, dir, .. }) = kid else {
                tiles.push(tile);
                continue;
            };
            let mine = owner.unwrap_or(&path).to_path_buf();
            let opens = dir.filter(|_| tw >= 9 && th >= 3); // a folder too small to open takes its contents' colour
            tile.name = show(name(&path)) + if dir.is_some() { "/" } else { "" };
            tile.kind = match dir {
                _ if opens.is_some() => FOLDER,
                Some(d) => self.mostly(d),
                None => kind(name(&path)),
            };
            (tile.path, tile.owner) = (Some(path), Some(mine.clone()));
            tiles.push(tile);
            if let Some(d) = opens {
                self.nest(tree, d, (x0 + 1, y0 + 1, tw - 1, th - 1), depth + 1, Some(&mine), tiles);
            }
        }
    }
}

/// The top-level tile reached by moving from `path` in a direction.
pub fn neighbour(tiles: &[Tile], path: Option<&Path>, dx: i32, dy: i32) -> Option<PathBuf> {
    let tops: Vec<&Tile> = tiles.iter().filter(|t| t.depth == 0 && t.path.is_some()).collect();
    let Some(here) = tops.iter().find(|t| t.path.as_deref() == path) else {
        return tops.first().and_then(|t| t.path.clone());
    };
    let mid = |t: &Tile| (t.x as f64 + t.w as f64 / 2.0, (t.y as f64 + t.h as f64 / 2.0) * 2.0);
    let (cx, cy) = mid(here);
    let cost = |t: &Tile| {
        // distance to the facing edge, then how far off-line it is
        let ahead = match (dx, dy) {
            (1.., _) => t.x - here.x - here.w,
            (..=-1, _) => here.x - t.x - t.w,
            (0, 1..) => 2 * (t.y - here.y - here.h),
            _ => 2 * (here.y - t.y - t.h),
        };
        let (lo, hi, at) = if dx != 0 { (t.y * 2, (t.y + t.h) * 2, cy) } else { (t.x, t.x + t.w, cx) };
        let off = (lo as f64 - at).max(at - hi as f64).max(0.0);
        (ahead >= 0).then(|| (off * 3.0 + ahead as f64, (mid(t).1 - cy).abs() + (mid(t).0 - cx).abs()))
    };
    tops.iter().filter(|t| t.path != here.path).filter_map(|t| Some((cost(t)?, &t.path)))
        .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap().then_with(|| a.1.cmp(b.1)))
        .map_or(path.map(Path::to_path_buf), |o| o.1.clone())
}
