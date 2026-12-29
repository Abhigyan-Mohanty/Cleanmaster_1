//! Duplicates: size -> first and last 16 KiB -> full BLAKE3, so only real candidates are read in full.
use crate::engine::human;
use crate::fsx;
use crate::tree::{offered, Big, Tree};
use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};

const END: u64 = 16 << 10;
const CHUNK: u64 = 1 << 20;
type Hash = [u8; 32];

/// Identical files, oldest first.
#[derive(Clone, Debug)]
pub struct Group {
    pub size: u64,
    pub files: Vec<Big>,
}

#[derive(Default)]
pub struct Duplicates {
    pub stop: AtomicBool,
    pub done: AtomicBool,
    pub groups: Mutex<Vec<Group>>,
    stage: AtomicU8,
    read: AtomicU64,
    total: AtomicU64,
}

pub fn threads() -> usize {
    std::thread::available_parallelism().map_or(4, |n| n.get())
}

/// Run `f(0..n)` on all cores, handing the numbers out in order.
fn spread(n: usize, stop: &AtomicBool, f: impl Fn(usize) + Sync) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..threads().min(n) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Relaxed);
                if i >= n || stop.load(Relaxed) {
                    break;
                }
                f(i);
            });
        }
    });
}

/// Open the file only if it is still the one that was scanned.
fn open(f: &Big) -> io::Result<File> {
    let file = fsx::open_file(&f.path)?;
    if same(&file, f) { Ok(file) } else { Err(io::Error::other("changed")) }
}

fn same(file: &File, f: &Big) -> bool {
    fsx::fstat(file).is_ok_and(|s| (s.key(), s.mtime, s.len) == (f.key, f.mtime, f.len))
}

fn ends(f: &Big) -> io::Result<Hash> {
    let file = open(f)?;
    let mut buf = [0; 2 * END as usize];
    let n = END.min(f.len) as usize;
    file.read_exact_at(&mut buf[..n], 0)?;
    file.read_exact_at(&mut buf[n..2 * n], f.len - n as u64)?;
    Ok(*blake3::hash(&buf[..2 * n]).as_bytes())
}

/// Reading one file in full, by several threads at once: the result is the hash of the hashes of its chunks.
struct Full {
    group: usize,
    file: Big,
    open: Mutex<Option<Arc<File>>>,
    chunks: Mutex<Vec<Hash>>,
    left: AtomicU64,
    failed: AtomicBool,
    hash: Mutex<Option<Hash>>,
}

impl Full {
    fn chunk(&self, n: u64) -> io::Result<()> {
        thread_local!(static BUF: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) });
        let file = {
            let mut slot = self.open.lock().unwrap();
            match &*slot {
                Some(f) => f.clone(),
                None => slot.insert(Arc::new(open(&self.file)?)).clone(),
            }
        };
        let len = CHUNK.min(self.file.len - n * CHUNK) as usize;
        let hash = BUF.with_borrow_mut(|b| {
            b.resize(CHUNK as usize, 0);
            file.read_exact_at(&mut b[..len], n * CHUNK)?;
            io::Result::Ok(*blake3::hash(&b[..len]).as_bytes())
        })?;
        self.chunks.lock().unwrap()[n as usize] = hash;
        Ok(())
    }

    fn finish(&self) {
        let Some(file) = self.open.lock().unwrap().take() else { return };
        // do not leave gigabytes of media behind in the page cache
        fsx::drop_pages(&file);
        if !self.failed.load(Acquire) && same(&file, &self.file) {
            *self.hash.lock().unwrap() = Some(*blake3::hash(self.chunks.lock().unwrap().as_flattened()).as_bytes());
        }
    }
}

/// Files of one size, split by hash; files without a hash and files without a partner fall out.
fn split(files: Vec<(Big, Option<Hash>)>) -> Vec<Vec<Big>> {
    let mut by: HashMap<Hash, Vec<Big>> = HashMap::new();
    for (f, h) in files {
        if let Some(h) = h {
            by.entry(h).or_default().push(f);
        }
    }
    let mut out: Vec<_> = by.into_values().filter(|g| g.len() > 1).collect();
    out.iter_mut().for_each(|g| g.sort_by(|a, b| (a.mtime, a.path.as_os_str().len(), &a.path)
                                                    .cmp(&(b.mtime, b.path.as_os_str().len(), &b.path))));
    out.sort_by(|a, b| a[0].path.cmp(&b[0].path));
    out
}

impl Duplicates {
    /// Files worth comparing.
    pub fn candidates(tree: &Tree) -> Vec<Big> {
        tree.big.iter().filter(|f| offered(&f.path, &tree.root)).cloned().collect()
    }

    pub fn stage(&self) -> String {
        let (read, total) = (self.read.load(Relaxed), self.total.load(Relaxed));
        match self.stage.load(Relaxed) {
            0 => "starting".into(),
            1 => format!("quick check {read}/{total}"),
            _ => format!("full check {} of {}", human(read), human(total)),
        }
    }

    fn begin(&self, stage: u8, total: u64) {
        self.read.store(0, Relaxed);
        self.total.store(total, Relaxed);
        self.stage.store(stage, Relaxed);
    }

    pub fn run(&self, files: Vec<Big>) {
        let mut by_size: HashMap<u64, Vec<Big>> = HashMap::new();
        for f in files {
            by_size.entry(f.len).or_default().push(f);
        }
        let flat: Vec<(Big, Mutex<Option<Hash>>)> =
            by_size.into_values().filter(|g| g.len() > 1).flatten().map(|f| (f, Mutex::default())).collect();
        self.begin(1, flat.len() as u64);
        spread(flat.len(), &self.stop, |i| {
            *flat[i].1.lock().unwrap() = ends(&flat[i].0).ok();
            self.read.fetch_add(1, Relaxed);
        });
        let hashed: Vec<_> = flat.into_iter().map(|(f, h)| (f, h.into_inner().unwrap())).collect();
        let mut groups: Vec<Vec<Big>> = hashed.chunk_by(|a, b| a.0.len == b.0.len).flat_map(|g| split(g.to_vec())).collect();
        // biggest savings first
        groups.sort_by(|a, b| (b[0].len * (b.len() as u64 - 1)).cmp(&(a[0].len * (a.len() as u64 - 1)))
                                 .then_with(|| a[0].path.cmp(&b[0].path)));
        if !self.stop.load(Relaxed) {
            self.full(groups);
        }
        self.done.store(true, Release);
    }

    fn full(&self, groups: Vec<Vec<Big>>) {
        let left: Vec<AtomicUsize> = groups.iter().map(|g| AtomicUsize::new(g.len())).collect();
        let mut first = vec![0];
        let mut files = Vec::new();
        let mut jobs: Vec<(u32, u32)> = Vec::new();
        for (group, g) in groups.into_iter().enumerate() {
            for file in g {
                let n = file.len.div_ceil(CHUNK).max(1);
                jobs.extend((0..n as u32).map(|c| (files.len() as u32, c)));
                files.push(Full { group, file, open: Mutex::default(), chunks: Mutex::new(vec![[0; 32]; n as usize]),
                                  left: AtomicU64::new(n), failed: AtomicBool::new(false), hash: Mutex::default() });
            }
            first.push(files.len());
        }
        self.begin(2, files.iter().map(|f| f.file.len).sum());
        // groups finish out of order but are shown in order: (next to show, finished ones waiting)
        let waiting: Mutex<(usize, HashMap<usize, Vec<Group>>)> = Mutex::default();
        spread(jobs.len(), &self.stop, |i| {
            let (f, chunk) = (&files[jobs[i].0 as usize], jobs[i].1 as u64);
            if !f.failed.load(Relaxed) && f.chunk(chunk).is_err() {
                f.failed.store(true, Release);
            }
            self.read.fetch_add(CHUNK.min(f.file.len - chunk * CHUNK), Relaxed);
            if f.left.fetch_sub(1, AcqRel) != 1 {
                return;
            }
            f.finish();
            if left[f.group].fetch_sub(1, AcqRel) != 1 {
                return;
            }
            let all = files[first[f.group]..first[f.group + 1]].iter()
                .map(|f| (f.file.clone(), *f.hash.lock().unwrap())).collect();
            let found = split(all).into_iter().map(|g| Group { size: g[0].len, files: g }).collect();
            let mut w = waiting.lock().unwrap();
            w.1.insert(f.group, found);
            loop {
                let next = w.0;
                let Some(ready) = w.1.remove(&next) else { break };
                self.groups.lock().unwrap().extend(ready);
                w.0 += 1;
            }
        });
    }

    /// Is `path` safe to remove? Files may have changed since they were compared, so a copy that is not picked
    /// must still be the same. Returns what is wrong.
    pub fn check(&self, path: &Path, picked: impl Fn(&Path) -> bool) -> Result<Big, String> {
        let groups = self.groups.lock().unwrap();
        let show = crate::engine::show(path);
        let Some(g) = groups.iter().find(|g| g.files.iter().any(|f| f.path == path)) else {
            return Err(format!("{show}: no other copy is left"));
        };
        let keep = g.files.iter().find(|f| !picked(&f.path) && f.path != path && f.unchanged());
        match keep {
            Some(k) if g.files.iter().any(|f| f.path == path && f.unchanged()) => Ok(k.clone()),
            _ => Err(format!("{show}: changed since it was compared")),
        }
    }

    pub fn drop_file(&self, path: &Path) {
        let mut groups = self.groups.lock().unwrap();
        groups.iter_mut().for_each(|g| g.files.retain(|f| f.path != path));
        groups.retain(|g| g.files.len() > 1);
    }
}
