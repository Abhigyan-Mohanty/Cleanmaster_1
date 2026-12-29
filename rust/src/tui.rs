//! The interface. Deletions run on the plain terminal so sudo and apt can ask their own questions.
use crate::catalog::{self, Item, COST, EXTREME, LEVELS, MODES, REVIEW, RISKY, SAFE};
use crate::dups::Duplicates;
use crate::engine::{self, human, human_or, name, short, MIB};
use crate::fsx;
use crate::screen::{Grid, Style, Terminal};
use crate::sys::{self, check, read_line, Stopped};
use crate::tree::{self, Background, Tree};
use crate::treemap::{neighbour, Map, Tile, KINDS, MOST};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TABS: [&str; 6] = ["Clean", "Explore", "Big files", "Duplicates", "Dev junk", "Map"];
const KEYS: [&str; 6] = ["+/- mode  space pick  s safe  m safe+costs  n none  h small  r rescan  ENTER clean",
    "ENTER open  left back  g home/disk  space pick  n none  t move to Trash",
    "space pick  n none  o sort by size/age  t move to Trash",
    "space pick  a all but oldest  n none  t move to Trash  l link (mode 4)",
    "space pick  a all idle 30+ days  n none  ENTER delete",
    "arrows/click move  ENTER zoom in  b back  g home/disk  space pick  t Trash"];
const HIDE_BELOW: u64 = MIB;
/// Background colours of the map: (256-colour, 8-colour), in the order of KINDS.
const MAP_COLOURS: [(u8, u8); 9] = [(240, 4), (167, 1), (72, 2), (179, 3), (133, 5), (74, 6), (109, 4), (187, 7), (246, 7)];
/// green, yellow, red, cyan, magenta, cyan (1 to 6)
const COLOURS: [u8; 6] = [2, 3, 1, 6, 5, 6];

fn colour(n: usize) -> Style {
    match n {
        0 => Style::default(),
        7 => Style::fg(1).bold(),
        8 => Style { underline: true, ..Style::fg(1).bold() },
        _ => Style::fg(COLOURS[n - 1]),
    }
}

/// What can be picked: a Clean item by its number in the scan, everything else by path.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub enum Pick {
    Item(usize),
    Path(PathBuf),
}

impl Pick {
    fn path(&self) -> &Path {
        match self {
            Pick::Path(p) => p,
            Pick::Item(_) => Path::new(""),
        }
    }
}

/// A line; without `key` it is a heading.
pub struct Row {
    pub key: Option<Pick>,
    pub text: String,
    colour: usize,
    size: Option<u64>,
    detail: String,
}

fn row(path: &Path, text: String, size: u64, detail: String) -> Row {
    Row { key: Some(Pick::Path(path.into())), text, colour: 0, size: Some(size), detail }
}

fn heading(text: String) -> Row {
    Row { key: None, text, colour: 4, size: None, detail: String::new() }
}

#[derive(Default)]
pub struct Batch {
    pub items: Mutex<Vec<Arc<Item>>>,
    done: AtomicBool,
    problem: Mutex<Option<String>>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Input {
    Up, Down, Left, Right, PageUp, PageDown, Home, End, Enter, Back, Tab,
    Char(char),
    Click(i32, i32),
}

/// Something that needs the plain terminal.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    Clean,
    Trash,
    Link,
    Dev,
}

struct Dev {
    label: PathBuf,
    /// (path, bytes)
    paths: Vec<(PathBuf, u64)>,
    /// None for the lumped Python caches.
    idle: Option<f64>,
    note: &'static str,
}

fn is_env(p: &Path) -> bool {
    ["venv", ".venv", "env"].iter().any(|e| name(p) == *e)
}

pub struct App {
    pub root: PathBuf,
    home: PathBuf,
    pub cwd: PathBuf,
    dry: bool,
    pub mode: usize,
    pub tab: usize,
    pub msg: String,
    pub quit: bool,
    pub pos: [usize; 6],
    top: [usize; 6],
    pub sel: [HashSet<Pick>; 6],
    pub show_small: bool,
    by_age: bool,
    pub batch: Arc<Batch>,
    pub tree: Option<Tree>,
    scan: Option<Background>,
    pub dups: Option<Arc<Duplicates>>,
    map: Option<(u64, Map)>,
    tiles: Option<((u64, PathBuf, i32, i32), Vec<Tile>)>,
    peek: String,
    sizes: HashMap<Pick, u64>,
    many_colours: bool,
}

impl App {
    /// Without starting any scan.
    pub fn idle(root: &Path, dry: bool) -> App {
        let var = |v| std::env::var(v).unwrap_or_default();
        App { root: root.into(), home: root.into(), cwd: root.into(), dry, mode: 3, tab: 0, msg: String::new(), quit: false,
              pos: [0; 6], top: [0; 6], sel: Default::default(), show_small: false, by_age: false, batch: Default::default(),
              tree: None, scan: None, dups: None, map: None, tiles: None, peek: String::new(), sizes: HashMap::new(),
              many_colours: var("TERM").contains("256") || !var("COLORTERM").is_empty()
                  || ["kitty", "alacritty", "ghostty", "foot"].iter().any(|t| var("TERM").contains(t)) }
    }

    // ---------------------------------------------------------------- scanning
    pub fn rescan(&mut self, tree: bool) {
        if tree {
            self.rescan_tree();
        }
        self.sel[0].clear();
        let batch = Arc::new(Batch::default());
        self.batch = batch.clone();
        std::thread::spawn(move || {
            if let Err(e) = catalog::scan(&|i| batch.items.lock().unwrap().push(Arc::new(i))) {
                *batch.problem.lock().unwrap() = Some(format!("Scan problem: {e}"));
            }
            batch.done.store(true, Ordering::Release);
        });
    }

    fn stop_dups(&mut self) {
        if let Some(d) = self.dups.take() {
            d.stop.store(true, Ordering::Relaxed);
        }
    }

    fn rescan_tree(&mut self) {
        self.stop_dups();
        (self.tree, self.map, self.tiles) = (None, None, None);
        self.scan = Some(Background::start(self.root.clone())); // dropping the old one stops it
        self.cwd = self.root.clone();
        self.sel[1..].iter_mut().for_each(HashSet::clear);
    }

    /// Take over finished work from the other threads.
    fn tick(&mut self) {
        if self.tree.is_none() {
            self.tree = self.scan.as_ref().and_then(Background::take);
        }
        if let Some(p) = self.batch.problem.lock().unwrap().take() {
            self.msg = p;
        }
        // Reading every candidate is heavy on disk, so it only starts when the tab is opened.
        if let (3, None, Some(tree)) = (self.tab, &self.dups, &self.tree) {
            let (d, files) = (Arc::new(Duplicates::default()), Duplicates::candidates(tree));
            self.dups = Some(d.clone());
            std::thread::spawn(move || d.run(files));
        }
    }

    fn working(&self) -> bool {
        self.tree.is_none() || !self.batch.done.load(Ordering::Acquire)
            || self.dups.as_ref().is_some_and(|d| !d.done.load(Ordering::Acquire))
    }

    // ---------------------------------------------------------------- rows
    pub fn rows(&mut self) -> Vec<Row> {
        match self.tab {
            0 => self.rows_clean(),
            1 => self.rows_explore(),
            2 => self.rows_big(),
            3 => self.rows_dups(),
            4 => self.rows_dev(),
            _ => self.rows_map(),
        }
    }

    fn items(&self) -> Vec<Arc<Item>> {
        self.batch.items.lock().unwrap().clone()
    }

    pub fn visible(&self) -> Vec<(usize, Arc<Item>)> {
        self.items().into_iter().enumerate()
            .filter(|(_, i)| i.level < self.mode && (self.show_small || i.size.is_none_or(|s| s >= HIDE_BELOW))).collect()
    }

    pub fn rows_clean(&self) -> Vec<Row> {
        let (mut rows, items) = (vec![], self.visible());
        for group in ["Yours", "System", "Browsers", "App caches", "Graphics", "Developer"] {
            let mut mine: Vec<_> = items.iter().filter(|i| i.1.group == group).collect();
            mine.sort_by(|a, b| b.1.size.unwrap_or(0).cmp(&a.1.size.unwrap_or(0)).then_with(|| a.1.name.cmp(&b.1.name)));
            if !mine.is_empty() {
                rows.push(heading(format!("{group}  {}", human(mine.iter().filter_map(|i| i.1.size).sum()))));
            }
            for (n, i) in mine {
                let tag = if i.busy { "in use" } else { LEVELS[i.level] };
                let lock = if i.root() { " (password)" } else { "" };
                let paths = if i.paths.is_empty() { &i.compact } else { &i.paths };
                let list = if i.cmds.is_empty() { paths.iter().take(6).map(|p| short(p)).collect::<Vec<_>>().join(", ") }
                           else { i.cmds.iter().map(|c| c.join(" ")).collect::<Vec<_>>().join(" && ") };
                rows.push(Row { key: Some(Pick::Item(*n)), text: format!("{tag:<7} {}{lock}", i.name),
                                colour: if i.busy { 5 } else { [1, 2, 3, 7, 8][i.level] }, size: i.size,
                                detail: format!("{}\n{list}", i.note) });
            }
        }
        rows
    }

    fn rows_explore(&self) -> Vec<Row> {
        let Some(tree) = &self.tree else { return vec![] };
        let mut out: Vec<(PathBuf, String, usize, u64)> = vec![];
        if let Some(d) = tree.find(&self.cwd) {
            for &k in &tree.dirs[d as usize].kids {
                let p = tree.path(k);
                let label = engine::show(name(&p)) + "/";
                out.push((p, label, 0, tree.dirs[k as usize].size));
            }
        }
        for p in engine::contents(&[self.cwd.clone()]) {
            if let Some(st) = fsx::lstat(&p).ok().filter(|s| !s.is_dir()) {
                let label = engine::show(name(&p));
                out.push((p, label, 6, st.alloc));
            }
        }
        out.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
        let most = out.first().map_or(1, |r| r.3.max(1)) as f64;
        out.into_iter().map(|(p, n, c, s)| {
            let bar = "#".repeat((12.0 * s as f64 / most).round_ties_even() as usize);
            Row { colour: c, ..row(&p, format!("{bar:<12} {n}"), s, short(&p)) }
        }).collect()
    }

    fn rows_map(&mut self) -> Vec<Row> {
        let Some(tree) = &self.tree else { return vec![] };
        if self.map.as_ref().is_none_or(|m| m.0 != tree.edits) {
            self.map = Some((tree.edits, Map::new(tree)));
        }
        let (Some((_, map)), Some(d)) = (&self.map, tree.find(&self.cwd)) else { return vec![] };
        map.children(tree, d).0.into_iter().take(MOST).filter(|k| k.size > 0)
            .map(|k| row(&k.path, engine::show(name(&k.path)), k.size, short(&k.path))).collect()
    }

    fn rows_big(&self) -> Vec<Row> {
        let Some(tree) = &self.tree else { return vec![] };
        let mut files: Vec<_> = tree.big.iter().take(500).collect();
        if self.by_age {
            files.sort_by_key(|f| f.mtime);
        }
        let now = sys::now();
        files.into_iter().map(|f| row(&f.path, format!("{:>5.0}d  {}", (now - f.mtime.0 as f64) / 86400.0, short(&f.path)),
                                      f.size, engine::show(&f.path))).collect()
    }

    fn rows_dups(&self) -> Vec<Row> {
        let mut rows = vec![];
        let Some(d) = &self.dups else { return rows };
        for (n, g) in d.groups.lock().unwrap().iter().enumerate() {
            rows.push(heading(format!("Set {}: {} identical files, {} each", n + 1, g.files.len(), human(g.size))));
            rows.extend(g.files.iter().map(|f| row(&f.path, short(&f.path), g.size, format!(
                "Changed {}. At least one copy in every set is always kept.\n{}", sys::local(f.mtime.0).0, engine::show(&f.path)))));
        }
        rows
    }

    /// Bytecode folders are lumped together.
    fn dev_items(&self) -> Vec<Dev> {
        let Some(tree) = &self.tree else { return vec![] };
        let (mut out, mut tiny) = (vec![], vec![]);
        for (path, id, newest) in &tree.artifacts {
            let sized = (path.clone(), tree.dirs[*id as usize].size);
            if tree::always_junk(name(path)) {
                tiny.push(sized);
                continue;
            }
            let idle = if *newest != 0 { (sys::now() - *newest as f64) / 86400.0 } else { 0.0 };
            out.push(Dev { label: path.clone(), paths: vec![sized], idle: Some(idle), note: if is_env(path) {
                "A virtualenv. Reinstall its packages to use the project again; anything you installed by hand and did not \
                 write down is lost." } else { "Generated. The project's install or build command makes it again." } });
        }
        if !tiny.is_empty() {
            out.push(Dev { label: "python-caches".into(), paths: tiny, idle: None,
                           note: "Bytecode, test and linter caches. Python makes them again by itself." });
        }
        out
    }

    fn rows_dev(&self) -> Vec<Row> {
        let mut rows: Vec<Row> = self.dev_items().into_iter().map(|d| {
            let (days, text) = match d.idle {
                Some(n) => (format!("idle {n:.0}d"), short(&d.label)),
                None => (String::new(), format!("Python caches in {} folders", d.paths.len())),
            };
            row(&d.label, format!("{days:<10} {text}"), d.paths.iter().map(|p| p.1).sum(), d.note.into())
        }).collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.size));
        rows
    }

    fn status(&self) -> String {
        if self.tab == 0 {
            let mut text = format!("Mode {} of 5: {}.", self.mode, MODES[self.mode - 1]);
            if !self.batch.done.load(Ordering::Acquire) {
                return text + " scanning...";
            }
            let items = self.items();
            let above: Vec<_> = items.iter().filter(|i| i.level >= self.mode).collect();
            let hidden = items.len().saturating_sub(self.visible().len() + above.len());
            if !above.is_empty() {
                text += &format!(" Higher modes: {} more, {} (press +).", above.len(),
                                 human(above.iter().filter_map(|i| i.size).sum()));
            }
            if hidden > 0 {
                text += &format!(" {hidden} under 1 MB hidden.");
            }
            return text;
        }
        let Some(tree) = &self.tree else {
            let n = self.scan.as_ref().map_or(0, |s| s.progress.files.load(Ordering::Relaxed)).to_string();
            let grouped = n.as_bytes().rchunks(3).rev().map(|c| std::str::from_utf8(c).unwrap()).collect::<Vec<_>>().join(",");
            return format!("scanning {}: {grouped} files...", short(&self.root));
        };
        match (self.tab, &self.dups) {
            (1 | 5, _) => format!("{}  {}", short(&self.cwd), human_or(tree.size(&self.cwd))),
            (3, Some(d)) => {
                let saved = d.groups.lock().unwrap().iter().map(|g| g.size * (g.files.len() as u64 - 1)).sum();
                format!("{} in extra copies{}", human(saved),
                        if d.done.load(Ordering::Acquire) { String::new() } else { format!("  ({})", d.stage()) })
            }
            _ => String::new(),
        }
    }

    // ---------------------------------------------------------------- drawing
    pub fn draw(&mut self, w: i32, h: i32, rows: &[Row]) -> Grid {
        let mut g = Grid::new(w, h);
        if h < 14 || w < 72 {
            g.put(0, 0, "Please make the window larger (72x14).", Style::default());
            return g;
        }
        let bar = Style::default().reverse();
        g.fill(0, 0, w - 1, bar);
        g.put(0, 1, &format!("Cleanmaster_1{}", if self.dry { "  DRY RUN" } else { "" }), bar.bold());
        let d = sys::disk(&self.root);
        let frac = d.used as f64 / d.total.max(1) as f64;
        let info = format!("{} free of {} [{:<20}] {:.0}% ", human(d.free), human(d.total),
                           "#".repeat((20.0 * frac).round_ties_even() as usize), frac * 100.0);
        g.put(0, (w - 1 - info.len() as i32).max(26), &info, bar);
        let mut x = 1;
        for (n, t) in TABS.iter().enumerate() {
            g.put(1, x, &format!(" {} {t} ", n + 1), if n == self.tab { bar } else { Style::default() });
            x += t.len() as i32 + 5;
        }
        let status = self.status();
        g.put(2, 1, &status, colour(6));

        let t = self.tab;
        let view = (h - 8) as usize;
        let last = rows.len().saturating_sub(1);
        let mut pos = self.pos[t].min(last);
        if rows.get(pos).is_some_and(|r| r.key.is_none()) {
            pos = (pos + 1).min(last);
        }
        self.pos[t] = pos;
        if t == 5 && self.map.is_some() && self.tree.is_some() {
            self.draw_map(&mut g, rows);
            self.footer(&mut g, rows);
            return g;
        }
        let top = if pos <= self.top[t] { self.top[t].min(pos.saturating_sub(1)) } else { self.top[t].max((pos + 1).saturating_sub(view)) };
        let top = top.min(rows.len().saturating_sub(view));
        self.top[t] = top;
        for (n, r) in rows.iter().enumerate().skip(top).take(view) {
            let y = (3 + n - top) as i32;
            let style = colour(r.colour);
            let Some(key) = &r.key else {
                g.put(y, 1, &r.text, style.bold());
                continue;
            };
            let style = if n == pos { style.reverse() } else { style };
            let mark = if self.sel[t].contains(key) { "[x]" } else { "[ ]" };
            g.fill(y, 1, w - 2, style);
            g.put(y, 1, &format!("{mark} {:>7}  {}", human_or(r.size), r.text), style);
        }
        if rows.is_empty() && !status.starts_with("scan") && !(t == 0 && status.ends_with("scanning...")) {
            g.put(4, 2, "Nothing here.", Style::default());
        }
        g.put(h - 5, 0, &"-".repeat(w as usize), colour(6));
        if let Some(r) = rows.get(pos) {
            let mut lines = vec![];
            for l in r.detail.split('\n') {
                let chars: Vec<char> = l.chars().collect();
                lines.extend(chars.chunks((w - 3) as usize).map(|c| c.iter().collect::<String>()));
            }
            for (n, l) in lines.iter().take(3).enumerate() {
                g.put(h - 4 + n as i32, 1, l, Style::default());
            }
        }
        self.footer(&mut g, rows);
        g
    }

    fn map_style(&self, kind: usize) -> Style {
        let (rich, plain) = MAP_COLOURS[kind];
        if self.many_colours {
            Style { fg: Some(if rich != 240 { 16 } else { 7 }), bg: Some(rich), ..Style::default() }
        } else {
            Style { fg: Some(if [2, 3, 6, 7].contains(&plain) { 0 } else { 7 }), bg: Some(plain), ..Style::default() }
        }
    }

    /// Nested boxes in lines 3 to h-6; the area of a box is its share of the space.
    fn draw_map(&mut self, g: &mut Grid, rows: &[Row]) {
        let (Some(tree), Some((edits, map))) = (&self.tree, &self.map) else { return };
        let want = (*edits, self.cwd.clone(), g.h, g.w);
        if self.tiles.as_ref().is_none_or(|t| t.0 != want) {
            let tiles = tree.find(&self.cwd).map(|d| map.layout(tree, d, 0, 3, g.w - 1, g.h - 8)).unwrap_or_default();
            self.tiles = Some((want, tiles));
        }
        let tiles = &self.tiles.as_ref().unwrap().1;
        let current = rows.get(self.pos[5]);
        let chosen = current.and_then(|r| r.key.as_ref()).map(Pick::path);
        let mark = Style::default().reverse();
        for t in tiles {
            let here = chosen.is_some() && t.owner.as_deref() == chosen && t.depth == 0;
            let picked = t.owner.as_ref().is_some_and(|o| self.sel[5].contains(&Pick::Path(o.clone())));
            let style = if picked { Style { fg: Some(7), bg: Some(1), ..Style::default() } } else { self.map_style(t.kind) };
            for y in t.y..t.y + t.h {
                g.fill(y, t.x, t.w, style);
                if t.w > 1 {
                    g.put_max(y, t.x, "\u{258f}", style, t.x + 1);
                }
            }
            let full = format!("{} {}", t.name, human(t.size));
            let label = if (full.chars().count() as i32) < t.w { full } else { t.name.clone() };
            g.put_max(t.y, t.x + 1, &label, if t.depth == 0 { style.bold() } else { style }, t.x + t.w);
            if here {
                g.fill(t.y, t.x, t.w, mark.bold());
                g.put_max(t.y, t.x, &format!(" {} {label}", if picked { 'x' } else { '>' }), mark.bold(), t.x + t.w);
            }
        }
        for t in tiles { // frame the chosen box last, so its contents do not cover it
            if t.depth == 0 && t.path.is_some() && t.path.as_deref() == chosen {
                for y in t.y..t.y + t.h {
                    g.fill(y, t.x, 1, mark);
                    g.fill(y, t.x + t.w - 1, 1, mark);
                }
                if t.h > 1 {
                    g.fill(t.y + t.h - 1, t.x, t.w, mark);
                }
            }
        }
        let mut x = 1;
        for (n, k) in KINDS.iter().enumerate() {
            g.put(g.h - 5, x, &format!(" {k} "), self.map_style(n));
            x += k.len() as i32 + 3;
        }
        if let Some(r) = current {
            let (size, total) = (r.size.unwrap_or(0), tree.size(&self.cwd).unwrap_or(1).max(1));
            g.put(g.h - 4, 1, &format!("{}  {}, {:.1}% of {}", r.detail, human(size), 100.0 * size as f64 / total as f64,
                                       short(&self.cwd)), Style::default());
            g.put(g.h - 3, 1, &self.peek, Style::default());
        }
    }

    fn footer(&mut self, g: &mut Grid, rows: &[Row]) {
        self.note_sizes(rows);
        let sel = &self.sel[self.tab];
        let sum = sel.iter().filter_map(|k| self.sizes.get(k)).sum();
        let text = if self.msg.is_empty() { format!("{} picked, {}   q quit  {}", sel.len(), human(sum), KEYS[self.tab]) }
                   else { self.msg.clone() };
        let bar = Style::default().reverse();
        g.fill(g.h - 1, 0, g.w - 1, bar);
        g.put(g.h - 1, 1, &text, bar);
    }

    fn note_sizes(&mut self, rows: &[Row]) {
        for r in rows {
            if let Some(k) = &r.key {
                self.sizes.insert(k.clone(), r.size.unwrap_or(0));
            }
        }
    }

    // ---------------------------------------------------------------- picking
    pub fn toggle(&mut self, key: &Pick) {
        if self.sel[self.tab].remove(key) {
            return;
        }
        if let Pick::Item(n) = key {
            match self.items().get(*n) {
                Some(i) if i.busy => {
                    self.msg = format!("{} is in use. Close the program, then press r.", i.name);
                    return;
                }
                Some(_) => {}
                None => return,
            }
        }
        if self.tab == 3 {
            let sel = &self.sel[3];
            let others = self.dups.as_ref().is_some_and(|d| d.groups.lock().unwrap().iter().any(|g| {
                g.files.iter().any(|f| f.path == key.path())
                    && g.files.iter().any(|f| f.path != key.path() && !sel.contains(&Pick::Path(f.path.clone())))
            }));
            if !others {
                self.msg = "One copy has to stay.".into();
                return;
            }
        }
        self.sel[self.tab].insert(key.clone());
    }

    fn keep_visible(&mut self) {
        let seen: HashSet<Pick> = self.visible().into_iter().map(|(n, _)| Pick::Item(n)).collect();
        self.sel[0].retain(|k| seen.contains(k)); // never keep a pick that is out of sight
    }

    pub fn key(&mut self, c: Input, rows: &[Row]) -> Option<Action> {
        use Input::*;
        self.msg.clear();
        let t = self.tab;
        if t == 5 && self.map_key(c, rows) {
            return None;
        }
        let last = rows.len().saturating_sub(1);
        let cur = rows.get(self.pos[t]).and_then(|r| r.key.clone());
        let step = match c {
            Down | Char('j') => 1,
            Up | Char('k') => -1,
            PageDown => 15,
            PageUp => -15,
            _ => 0,
        };
        match c {
            _ if step != 0 => {
                let mut p = (self.pos[t] as i64 + step).clamp(0, last as i64) as usize;
                if rows.get(p).is_some_and(|r| r.key.is_none()) { // skip over headings
                    p = if step > 0 || p == 0 { p + 1 } else { p - 1 };
                }
                self.pos[t] = p.min(last);
            }
            Home => self.pos[t] = 0,
            End => self.pos[t] = last,
            Char('q') => self.quit = true,
            Char(n @ '1'..='6') => self.tab = n as usize - '1' as usize,
            Tab => self.tab = (t + 1) % 6,
            Char('n') => self.sel[t].clear(),
            Char('r') => self.rescan(true),
            Char(' ') => {
                if let Some(k) = cur {
                    self.toggle(&k);
                    self.pos[t] = (self.pos[t] + 1).min(last);
                }
            }
            Char('s' | 'm') if t == 0 => {
                let limit = if c == Char('s') { SAFE } else { COST };
                self.sel[0] = self.visible().into_iter().filter(|(_, i)| i.level <= limit && !i.busy)
                    .map(|(n, _)| Pick::Item(n)).collect();
            }
            Char('h') if t == 0 => {
                self.show_small = !self.show_small;
                self.keep_visible();
            }
            Char('+' | '=' | '-') if t == 0 => {
                self.mode = if c == Char('-') { self.mode - 1 } else { self.mode + 1 }.clamp(1, 5);
                self.keep_visible();
                if self.mode > 3 {
                    self.msg = format!("{} mode: read the note of each item. Shortcuts still pick only safe/costs.",
                                       MODES[self.mode - 1]);
                }
            }
            Char('g') if t == 1 || t == 5 => {
                let slash = Path::new("/");
                self.root = if self.root != slash { slash.into() } else if self.home != slash { self.home.clone() }
                            else { engine::home().into() };
                self.rescan_tree();
            }
            Char('l') if t == 3 && !self.sel[3].is_empty() => {
                if self.mode >= 4 {
                    return Some(Action::Link);
                }
                self.msg = "Linking copies needs mode 4 (Clean tab, press +).".into();
            }
            Right | Char('l') | Enter if t == 1 => {
                if let Some(k) = cur.filter(|k| self.tree.as_ref().is_some_and(|t| t.find(k.path()).is_some())) {
                    (self.cwd, self.pos[1]) = (k.path().into(), 0);
                }
            }
            Left | Back if t == 1 && self.cwd != self.root => {
                let came = self.up();
                self.pos[1] = self.rows_explore().iter().position(|r| r.key == came).unwrap_or(0);
            }
            Char('o') if t == 2 => self.by_age = !self.by_age,
            Char('a') if t == 3 => {
                if let Some(d) = &self.dups {
                    self.sel[3] = d.groups.lock().unwrap().iter()
                        .flat_map(|g| g.files[1..].iter().map(|f| Pick::Path(f.path.clone()))).collect();
                }
            }
            Char('a') if t == 4 => {
                self.sel[4] = self.dev_items().into_iter().filter(|d| d.idle.is_none_or(|n| n >= 30.0))
                    .map(|d| Pick::Path(d.label)).collect();
            }
            Char('t') if [1, 2, 3, 5].contains(&t) && !self.sel[t].is_empty() => return Some(Action::Trash),
            Enter if t == 0 && !self.sel[0].is_empty() => return Some(Action::Clean),
            Enter if t == 4 && !self.sel[4].is_empty() => return Some(Action::Dev),
            _ => {}
        }
        None
    }

    /// Go to the folder above; returns the one we came from.
    fn up(&mut self) -> Option<Pick> {
        let above = self.cwd.parent().unwrap_or(&self.root).to_path_buf();
        Some(Pick::Path(std::mem::replace(&mut self.cwd, above)))
    }

    /// Keys that mean something different on the map. True if handled.
    fn map_key(&mut self, c: Input, rows: &[Row]) -> bool {
        let at = |p: &Path| rows.iter().position(|r| r.key.as_ref().is_some_and(|k| k.path() == p));
        let cur = rows.get(self.pos[5]).and_then(|r| r.key.clone());
        let tiles = self.tiles.as_ref().map_or(&[][..], |t| &t.1);
        let step = match c {
            Input::Left => (-1, 0),
            Input::Right => (1, 0),
            Input::Up => (0, -1),
            Input::Down => (0, 1),
            _ => (0, 0),
        };
        match c {
            _ if step != (0, 0) => {
                let to = neighbour(tiles, cur.as_ref().map(Pick::path), step.0, step.1);
                self.pos[5] = to.and_then(|p| at(&p)).unwrap_or(self.pos[5]);
            }
            Input::Click(x, y) => {
                let hit: Vec<&Tile> = tiles.iter()
                    .filter(|t| t.x <= x && x < t.x + t.w && t.y <= y && y < t.y + t.h).collect();
                let Some(owner) = hit.first().and_then(|t| t.owner.clone()) else { return true };
                let (Some(n), Some(deep)) = (at(&owner), hit.last()) else { return true };
                self.peek = format!("Clicked: {}  {}", deep.path.as_ref().map_or(deep.name.clone(), |p| short(p)), human(deep.size));
                if cur.as_ref().is_some_and(|c| c.path() == owner) {
                    self.zoom(cur);
                } else {
                    self.pos[5] = n;
                }
            }
            Input::Enter => self.zoom(cur),
            Input::Char('b') | Input::Back => {
                if self.cwd != self.root {
                    let came = self.up();
                    self.peek.clear();
                    self.pos[5] = self.rows_map().iter().position(|r| r.key == came).unwrap_or(0);
                }
            }
            Input::Char(' ') if cur.is_some() => self.toggle(&cur.unwrap()),
            _ => return false,
        }
        true
    }

    fn zoom(&mut self, to: Option<Pick>) {
        if let (Some(k), Some(tree)) = (to, &self.tree) {
            if tree.find(k.path()).is_some() {
                (self.cwd, self.pos[5]) = (k.path().into(), 0);
                self.peek.clear();
            }
        }
    }

    // ---------------------------------------------------------------- acting, on the plain terminal
    pub fn act(&mut self, a: Action) -> Result<(), Stopped> {
        match a {
            Action::Clean => self.do_clean(),
            Action::Trash => self.do_trash(),
            Action::Link => self.do_link(),
            Action::Dev => self.do_dev(),
        }
    }

    fn do_clean(&mut self) -> Result<(), Stopped> {
        let mut items: Vec<Arc<Item>> = self.items().into_iter().enumerate()
            .filter(|(n, _)| self.sel[0].contains(&Pick::Item(*n))).map(|(_, i)| i).collect();
        items.sort_by_key(|i| i.level);
        let Some(worst) = items.last().map(|i| i.level) else { return Ok(()) };
        say!("About to clean, about {}:\n", human(items.iter().filter_map(|i| i.size).sum()));
        for i in &items {
            say!("  {:>7}  {:<7} {}", human_or(i.size), LEVELS[i.level], i.name);
            if i.level >= REVIEW {
                say!("           ! {}", i.note);
            }
        }
        if items.iter().any(|i| !i.paths.is_empty()) {
            say!("\nFiles are deleted for good, not moved to the Trash.");
        }
        if worst == EXTREME {
            say!("\nEXTREME items change the system itself. Make a Timeshift snapshot first.");
        }
        let word = match worst {
            REVIEW => Some("DELETE"),
            RISKY => Some("RISKY"),
            EXTREME => Some("EXTREME"),
            _ => None,
        };
        if !confirm(word)? {
            return Ok(());
        }
        let done = run_items(&items, &self.root, self.dry);
        if !self.dry {
            self.rescan(false);
        }
        self.sel[0].clear();
        done
    }

    fn picked_paths(&self) -> Vec<PathBuf> {
        let sel = &self.sel[self.tab];
        let mut paths: Vec<PathBuf> = sel.iter().map(|k| k.path().to_path_buf())
            .filter(|p| !p.ancestors().skip(1).any(|a| sel.contains(&Pick::Path(a.into())))).collect();
        paths.sort();
        paths
    }

    fn do_trash(&mut self) -> Result<(), Stopped> {
        let paths = self.picked_paths();
        let rows = self.rows();
        self.note_sizes(&rows);
        let sized: Vec<(PathBuf, u64)> = paths.into_iter().map(|p| {
            let known = self.tree.as_ref().and_then(|t| t.size(&p)).filter(|n| *n > 0)
                .or_else(|| self.sizes.get(&Pick::Path(p.clone())).copied()).filter(|n| *n > 0);
            let n = known.unwrap_or_else(|| engine::measure(&[&p], None));
            (p, n)
        }).collect();
        say!("Move {} item(s), {}, to the Trash:\n", sized.len(), human(sized.iter().map(|p| p.1).sum()));
        list(sized.iter().map(|p| p.0.as_path()));
        say!("\nYou can restore them from the Trash. Space is freed when you empty it (Clean tab).");
        if !confirm(None)? {
            return Ok(());
        }
        let mut done = 0;
        let mut result = Ok(());
        for (p, n) in &sized {
            result = check();
            if result.is_err() {
                break;
            }
            let bad = if self.tab == 3 { self.check_dup(p).err() } else { None };
            if self.dry {
                say!("would move {}{}", short(p), bad.map_or(String::new(), |e| format!("  ({e})")));
                continue;
            }
            let errors = bad.map_or_else(|| engine::trash(p), |e| vec![e]);
            skipped(&errors);
            if errors.is_empty() {
                done += 1;
                engine::log(&format!("trashed {n} "), Some(p), "");
                self.forget(p, *n);
            }
        }
        if !self.dry {
            say!("Moved {done} of {}.", sized.len());
            self.rescan(false);
        }
        self.sel[1..].iter_mut().for_each(HashSet::clear);
        result
    }

    fn forget(&mut self, p: &Path, size: u64) {
        if let Some(t) = &mut self.tree {
            t.forget(p, size);
        }
        if let Some(d) = &self.dups {
            d.drop_file(p);
        }
    }

    fn do_link(&mut self) -> Result<(), Stopped> {
        let paths = self.picked_paths();
        let size = |p: &PathBuf| self.sizes.get(&Pick::Path(p.clone())).copied().unwrap_or(0);
        let sizes: Vec<u64> = paths.iter().map(size).collect();
        say!("Store {} copies, {}, only once (hard links).\n", paths.len(), human(sizes.iter().sum()));
        list(paths.iter().map(PathBuf::as_path));
        say!("\nEvery name stays where it is, but they become ONE file: editing one changes all of them, and they are\n\
              no longer a backup of each other. Good for music and films, bad for documents and project data.");
        if !confirm(Some("RISKY"))? {
            return Ok(());
        }
        let mut done = 0;
        let mut result = Ok(());
        for (p, n) in paths.iter().zip(sizes) {
            result = check();
            if result.is_err() {
                break;
            }
            let keep = self.check_dup(p);
            if self.dry {
                say!("would link {}{}", short(p), match keep {
                    Ok(k) => format!(" to {}", short(&k)),
                    Err(e) => format!("  ({e})"),
                });
                continue;
            }
            match keep {
                Err(e) => skipped(&[e]),
                Ok(keep) => {
                    let errors = engine::link_copy(&keep, p);
                    skipped(&errors);
                    if errors.is_empty() {
                        done += 1;
                        engine::log("linked ", Some(p), &format!(" to {}", engine::show(&keep)));
                        self.forget(p, n);
                    }
                }
            }
        }
        if !self.dry {
            say!("Linked {done} of {}.", paths.len());
        }
        self.sel[3].clear();
        result
    }

    /// The copy that stays if `path` goes, or why `path` must not go.
    pub fn check_dup(&self, path: &Path) -> Result<PathBuf, String> {
        let Some(d) = &self.dups else { return Err(format!("{}: no other copy is left", engine::show(path))) };
        d.check(path, |p| self.sel[3].contains(&Pick::Path(p.into()))).map(|f| f.path)
    }

    fn do_dev(&mut self) -> Result<(), Stopped> {
        let items: Vec<Dev> = self.dev_items().into_iter().filter(|d| self.sel[4].contains(&Pick::Path(d.label.clone()))).collect();
        let paths: Vec<&(PathBuf, u64)> = items.iter().flat_map(|d| &d.paths).collect();
        say!("Delete {} of generated files:\n", human(paths.iter().map(|p| p.1).sum()));
        for d in &items {
            say!("  {}", if d.idle.is_some() { short(&d.label) } else { format!("{} Python cache folders", d.paths.len()) });
        }
        let envs = paths.iter().any(|p| is_env(&p.0));
        if envs {
            say!("\nThis includes virtualenvs. Packages missing from requirements files will be lost.");
        }
        if !confirm(envs.then_some("DELETE"))? {
            return Ok(());
        }
        let opened = engine::open_paths();
        let mut result = Ok(());
        for (p, n) in paths {
            result = check();
            if result.is_err() {
                break;
            }
            if self.dry {
                say!("would delete {}", short(p));
                continue;
            }
            let errors = if engine::in_use(&[p], &opened) { vec![format!("{}: in use", engine::show(p))] } else { engine::delete(p) };
            skipped(&errors[..errors.len().min(3)]);
            result = check(); // stopped half-way: what is left still counts
            if result.is_err() {
                engine::log("stopped while deleting ", Some(p), "");
                break;
            }
            if errors.is_empty() {
                engine::log(&format!("deleted {n} "), Some(p), "");
                self.forget(p, *n);
            }
        }
        if result.is_ok() {
            say!("Done.");
        }
        self.sel[4].clear();
        result
    }

    // ---------------------------------------------------------------- main loop
    pub fn run(&mut self) -> std::io::Result<()> {
        let mut term = Terminal::new()?;
        self.rescan(true);
        while !self.quit {
            self.tick();
            let rows = self.rows();
            let (w, h) = term.size();
            term.show(self.draw(w, h, &rows))?;
            let wait = Duration::from_millis(if self.working() { 200 } else { 1000 });
            let Some(c) = next_input(wait)? else { continue };
            let Some(c) = c else {
                self.quit = true;
                continue;
            };
            if let Some(action) = self.key(c, &rows) {
                term.outside(|| {
                    sys::catch_interrupts();
                    print!("\x1b[2J\x1b[H");
                    if self.act(action).is_err() {
                        say!("\nStopped. What was already removed stays removed.");
                    }
                    sys::catch_interrupts();
                    prompt("\nPress Enter to go back. ");
                    let _ = read_line();
                })?;
            }
        }
        self.stop_dups();
        self.scan = None;
        Ok(())
    }
}

/// None: nothing happened or the window changed. Some(None): Ctrl-C.
fn next_input(wait: Duration) -> std::io::Result<Option<Option<Input>>> {
    if !event::poll(wait)? {
        return Ok(None);
    }
    Ok(match event::read()? {
        Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => Some(None),
            KeyCode::Char('h') if k.modifiers.contains(KeyModifiers::CONTROL) => Some(Some(Input::Back)),
            KeyCode::Char(_) if k.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => None,
            KeyCode::Char(c) => Some(Some(Input::Char(c))),
            KeyCode::Up => Some(Some(Input::Up)),
            KeyCode::Down => Some(Some(Input::Down)),
            KeyCode::Left => Some(Some(Input::Left)),
            KeyCode::Right => Some(Some(Input::Right)),
            KeyCode::PageUp => Some(Some(Input::PageUp)),
            KeyCode::PageDown => Some(Some(Input::PageDown)),
            KeyCode::Home => Some(Some(Input::Home)),
            KeyCode::End => Some(Some(Input::End)),
            KeyCode::Enter => Some(Some(Input::Enter)),
            KeyCode::Backspace => Some(Some(Input::Back)),
            KeyCode::Tab => Some(Some(Input::Tab)),
            _ => None,
        },
        Event::Mouse(m) if m.kind == MouseEventKind::Down(MouseButton::Left) =>
            Some(Some(Input::Click(m.column as i32, m.row as i32))),
        _ => None,
    })
}

fn prompt(text: &str) {
    use std::io::Write;
    print!("{text}");
    let _ = std::io::stdout().flush();
}

/// Ask; dangerous things need the given word typed out.
fn confirm(word: Option<&str>) -> Result<bool, Stopped> {
    prompt(&match word {
        Some(w) => format!("\nType {w} to go ahead: "),
        None => "\nGo ahead? [y/N] ".into(),
    });
    let yes = read_line()?.is_some_and(|a| agrees(a.trim(), word));
    if !yes {
        say!("Nothing was changed.");
    }
    Ok(yes)
}

pub fn agrees(answer: &str, word: Option<&str>) -> bool {
    word.map_or(["y", "Y", "yes"].contains(&answer), |w| answer == w)
}

fn list<'a>(paths: impl ExactSizeIterator<Item = &'a Path>) {
    let n = paths.len();
    paths.take(40).for_each(|p| say!("  {}", short(p)));
    if n > 40 {
        say!("  ... and {} more", n - 40);
    }
}

fn skipped(errors: &[String]) {
    errors.iter().for_each(|e| say!("  skipped: {e}"));
}

pub fn run_items(items: &[Arc<Item>], root: &Path, dry: bool) -> Result<(), Stopped> {
    let before = sys::disk(root).free;
    let need_sudo = !dry && items.iter().any(|i| i.root());
    if need_sudo {
        say!("\nSystem items need your password.");
    }
    let sudo = need_sudo && Command::new("sudo").arg("-v").status().is_ok_and(|s| s.success());
    for i in items {
        check()?;
        say!("\n{}", i.name);
        if catalog::still_busy(i) {
            say!("  skipped: in use");
            continue;
        }
        if i.root() && !sudo && !dry {
            say!("  skipped: no administrator access");
            continue;
        }
        let mut errors = vec![];
        let mut work = || -> Result<(), Stopped> {
            for p in &i.paths {
                check()?;
                if !i.still_ok(p) {
                    say!("  skipped, now in use or changed: {}", short(p));
                } else if dry {
                    match engine::guard(p) {
                        Ok(full) => say!("  would delete {}", short(&full)),
                        Err(e) => say!("  would skip: {e}"),
                    }
                } else {
                    errors.extend(engine::delete(p));
                }
            }
            for db in &i.compact {
                check()?;
                say!("  {} {}", if dry { "would compact" } else { "compacting" }, short(db));
                if !dry {
                    errors.extend(catalog::vacuum(db));
                }
            }
            for cmd in &i.cmds {
                check()?;
                say!("  $ {}", cmd.join(" "));
                if !dry && !Command::new(&cmd[0]).args(&cmd[1..]).status().is_ok_and(|s| s.success()) {
                    errors.push(format!("{} did not finish", cmd[..cmd.len().min(4)].join(" ")));
                }
            }
            check()
        };
        let stopped = work().is_err();
        skipped(&errors[..errors.len().min(5)]);
        if errors.len() > 5 {
            say!("  ... and {} more", errors.len() - 5);
        }
        if !dry {
            let size = i.size.map_or("None".into(), |n| n.to_string());
            engine::log(&format!("{} '{}' (estimated {size} bytes, {} skipped)",
                                 if stopped { "stopped while cleaning" } else { "cleaned" }, i.name, errors.len()), None, "");
        }
        if stopped {
            return Err(Stopped);
        }
    }
    if !dry {
        sys::sync();
        say!("\nFree space went up by {}.", human(sys::disk(root).free.saturating_sub(before)));
    }
    Ok(())
}

