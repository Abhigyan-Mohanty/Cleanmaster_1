//! What is known to pile up on a Linux Mint / Ubuntu machine, and the right way to remove each thing.
use crate::engine::{self, contents, existing, h, home, human, in_use, measure, open_paths, realpath, show, stale, Opened, MIB};
use crate::sys::{self, out, which};
use rayon::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

pub const SAFE: usize = 0;
pub const COST: usize = 1;
pub const REVIEW: usize = 2;
pub const RISKY: usize = 3;
pub const EXTREME: usize = 4;
pub const LEVELS: [&str; 5] = ["safe", "costs", "review", "risky", "extreme"];
/// A mode shows every item up to its level.
pub const MODES: [&str; 5] = ["Gentle", "Standard", "Deep", "Aggressive", "Extreme"];
const JOURNAL_KEEP: u64 = 200 * MIB;
const JOURNAL_MIN: u64 = 50 * MIB;
const INSTALLERS: [&str; 8] = [".deb", ".rpm", ".iso", ".img", ".appimage", ".run", ".exe", ".msi"];
const INSTALLER_DAYS: f64 = 7.0;
const TEMP_DAYS: f64 = 3.0;

/// Asked again for each path just before it is deleted.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Recheck {
    #[default]
    None,
    NotOpen,
    Stale,
}

#[derive(Clone, Debug, Default)]
pub struct Item {
    pub group: &'static str,
    pub name: String,
    pub level: usize,
    pub note: String,
    /// Deleted exactly as listed at scan time.
    pub paths: Vec<PathBuf>,
    /// Argument lists, never a shell; a leading "sudo" needs a password.
    pub cmds: Vec<Vec<String>>,
    /// None = cannot be known without running it.
    pub size: Option<u64>,
    /// If a process has a file open below these, it is in use.
    pub watch: Vec<PathBuf>,
    /// Flatpak id.
    pub app: String,
    pub busy: bool,
    /// SQLite files to shrink; nothing in them is deleted.
    pub compact: Vec<PathBuf>,
    pub recheck: Recheck,
}

impl Item {
    pub fn new(group: &'static str, name: impl Into<String>, level: usize, note: impl Into<String>) -> Item {
        Item { group, name: name.into(), level, note: note.into(), ..Item::default() }
    }
    fn paths(mut self, p: Vec<PathBuf>) -> Item {
        self.paths = p;
        self
    }
    fn watch(mut self, w: &[&Path]) -> Item {
        self.watch = w.iter().map(|p| p.to_path_buf()).collect();
        self
    }
    fn cmd(mut self, c: &[&str]) -> Item {
        self.cmds.push(c.iter().map(|s| s.to_string()).collect());
        self
    }
    fn size(mut self, n: u64) -> Item {
        self.size = Some(n);
        self
    }
    fn recheck(mut self, r: Recheck) -> Item {
        self.recheck = r;
        self
    }
    /// Does it need a password?
    pub fn root(&self) -> bool {
        self.cmds.iter().any(|c| c[0] == "sudo")
    }
    pub fn still_ok(&self, p: &Path) -> bool {
        match self.recheck {
            Recheck::None => true,
            Recheck::NotOpen => !in_use(&[p], &open_paths()),
            Recheck::Stale => stale(p, TEMP_DAYS, &open_paths()),
        }
    }
}

type Sizer = Box<dyn FnOnce() -> u64 + Send>;

/// Where the sources send what they find. A size that takes a walk is passed as a job for the thread pool.
pub struct Sink<'a>(&'a (dyn Fn(Item, Option<Sizer>) + Sync));

impl Sink<'_> {
    fn add(&self, i: Item) {
        (self.0)(i, None)
    }
    fn sized(&self, i: Item, size: impl FnOnce() -> u64 + Send + 'static) {
        (self.0)(i, Some(Box::new(size)))
    }
}

/// Everything a source finds, for the tests.
pub fn collect(source: impl Fn(&Sink)) -> Vec<Item> {
    let all = Mutex::new(Vec::new());
    source(&Sink(&|mut i, size| {
        i.size = size.map(|s| s()).or(i.size);
        all.lock().unwrap().push(i)
    }));
    all.into_inner().unwrap()
}

fn base(p: &Path) -> String {
    show(engine::name(p))
}

fn names(paths: &[PathBuf]) -> String {
    paths.iter().map(|p| base(p)).collect::<Vec<_>>().join(", ")
}

/// `existing` for several patterns below one folder.
fn below(dir: &Path, patterns: &[&str]) -> Vec<PathBuf> {
    patterns.iter().flat_map(|p| existing(dir, p)).collect()
}

fn dirs(list: &[&str]) -> Vec<PathBuf> {
    contents(&list.iter().map(|d| h(d)).collect::<Vec<_>>())
}

// ------------------------------------------------------------------ files in the home folder

/// Bytes that VACUUM would give back, read from the SQLite header without opening the database.
pub fn unused_pages(db: &Path) -> u64 {
    use std::io::Read;
    let mut head = [0u8; 100];
    let ok = std::fs::File::open(db).and_then(|mut f| f.read_exact(&mut head)).is_ok();
    if !ok || !head.starts_with(b"SQLite format 3\0") {
        return 0;
    }
    let page = u16::from_be_bytes([head[16], head[17]]) as u64;
    u32::from_be_bytes([head[36], head[37], head[38], head[39]]) as u64 * if page == 1 { 65536 } else { page }
}

pub fn vacuum(db: &Path) -> Vec<String> {
    use rusqlite::{Connection, OpenFlags};
    let work = || -> Result<(), String> {
        let full = engine::guard(db).map_err(|e| e.to_string())?;
        // never creates a file, unlike a plain open
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        let run = || {
            let con = Connection::open_with_flags(&full, flags)?;
            con.busy_timeout(Duration::from_secs(1))?;
            con.execute_batch("VACUUM")
        };
        run().map_err(|e| format!("{}: {e}", show(db)))
    };
    work().err().into_iter().collect()
}

const CHROMIUM_JUNK: [&str; 14] = ["Cache", "Code Cache", "GPUCache", "ShaderCache", "GrShaderCache", "GraphiteDawnCache",
    "DawnCache", "DawnGraphiteCache", "GPUPersistentCache", "BrowserMetrics", "DeferredBrowserMetrics", "DawnWebGPUCache",
    "Crash Reports", "Crashpad/completed"];
const BROWSERS: [(&str, &str); 6] = [("Brave", "BraveSoftware"), ("Chrome", "google-chrome"), ("Chromium", "chromium"),
    ("Edge", "microsoft-edge"), ("Vivaldi", "vivaldi"), ("Opera", "opera")];
const KNOWN_CACHE: [&str; 14] = ["thumbnails", "nvidia", "mesa_shader_cache", "mesa_shader_cache_db",
    "radv_builtin_shaders", "uv", "pip", "mozilla", "thunderbird", "arduino", "yarn", "go-build", "huggingface", "torch"];
/// Seen on Mint and confirmed to hold only things their app rebuilds. Any other ~/.cache folder is "review".
const DISPOSABLE: [&str; 30] = ["rhythmbox", "mintinstall", "flatpak", "fontconfig", "cura", "Ultimaker B.V.", "matplotlib",
    "mpv", "nvim", "gstreamer-1.0", "Webcamoid", "cs_backgrounds", "cs_themes", "neo_compiler_cache", "cinnamon", "ibus",
    "claude-cli-nodejs", "evolution", "kicad", "tree-sitter", "vlc", "gnome-software", "typescript", "node-gyp", "electron",
    "ms-playwright", "pre-commit", "babl", "gegl-0.4", "shotwell"];

fn is_browser(name: &std::ffi::OsStr) -> bool {
    BROWSERS.iter().any(|b| name == b.1)
}

pub fn databases(sink: &Sink) {
    let mut places: Vec<(&str, PathBuf, &[&str])> =
        BROWSERS.iter().map(|(n, f)| (*n, h(".config").join(f), &["*/*", "*"][..])).collect();
    places.push(("Firefox", h(".mozilla/firefox"), &["*/*.sqlite"]));
    places.push(("Thunderbird", h(".thunderbird"), &["*/*.sqlite"]));
    for (name, dir, patterns) in places {
        let dbs: Vec<(PathBuf, u64)> = below(&dir, patterns).into_iter().filter(|p| p.is_file())
            .map(|p| { let n = unused_pages(&p); (p, n) }).filter(|d| d.1 >= MIB / 4).collect();
        let mut i = Item::new("Browsers", format!("{name} databases (compact)"), COST,
                              "Closes the gaps left by deleted history. No entries are lost. Can take a minute.")
            .size(dbs.iter().map(|d| d.1).sum()).watch(&[&dir]);
        i.compact = dbs.into_iter().map(|d| d.0).collect();
        sink.add(i);
    }
}

pub fn browsers(sink: &Sink) {
    for (name, folder) in BROWSERS {
        let conf = h(".config").join(folder);
        let deep = |what: &[&str]| -> Vec<PathBuf> {
            ["", "*/", "*/*/"].iter().flat_map(|p| what.iter().map(move |j| format!("{p}{j}")))
                .flat_map(|p| existing(&conf, &p)).collect()
        };
        let mut junk = contents(&[h(".cache").join(folder)]);
        junk.extend(deep(&CHROMIUM_JUNK));
        sink.add(Item::new("Browsers", format!("{name} cache"), SAFE, "Pages load a little slower once. Logins, history, \
                 bookmarks and extensions are untouched.").paths(junk).watch(&[&conf]));
        sink.add(Item::new("Browsers", format!("{name} downloaded components"), COST, "Installer copies and on-device AI \
                 models. The browser downloads what it needs again.")
                 .paths(below(&conf, &["component_crx_cache", "extensions_crx_cache", "optimization_guide_model_store",
                                       "OptGuideOnDeviceModel"])).watch(&[&conf]));
        sink.add(Item::new("Browsers", format!("{name} offline site data"), REVIEW, "Service-worker storage. Web apps you \
                 use offline lose unsynced offline content.").paths(deep(&["Service Worker/CacheStorage"])).watch(&[&conf]));
    }
    sink.add(Item::new("Browsers", "Firefox cache", SAFE, "Pages load a little slower once. Profile data is untouched.")
             .paths(dirs(&[".cache/mozilla"])).watch(&[&h(".mozilla"), &h(".cache/mozilla")]));
    sink.add(Item::new("Browsers", "Thunderbird cache", SAFE, "Mail and settings are untouched.")
             .paths(dirs(&[".cache/thunderbird"])).watch(&[&h(".thunderbird")]));
}

pub fn apps(sink: &Sink) {
    for conf in engine::glob(&h(".config"), "*") {
        if !conf.is_dir() || is_browser(engine::name(&conf))
            || !(conf.join("Code Cache").is_dir() || conf.join("GPUCache").is_dir()) {
            continue;
        }
        sink.add(Item::new("App caches", format!("{} (Electron)", base(&conf)), SAFE, "Built-in browser cache of a desktop \
                 app. Settings and chats are kept.").paths(below(&conf, &CHROMIUM_JUNK)).watch(&[&conf]));
    }
    for d in existing(&h(".var/app"), "*/cache") {
        let dir = d.parent().unwrap();
        let mut i = Item::new("App caches", format!("{} (Flatpak)", base(dir)), SAFE, "Cache folder of a Flatpak app. Its \
                              data and config live elsewhere.").paths(contents(&[d.clone()])).watch(&[dir]);
        i.app = engine::name(dir).to_string_lossy().into_owned();
        sink.add(i);
    }
    for d in existing(&h(".cache"), "*") {
        let name = engine::name(&d);
        if KNOWN_CACHE.iter().any(|k| name == *k) || is_browser(name) || !d.is_dir() {
            continue;
        }
        let odd = ["pyvenv.cfg", ".git", "bin"].into_iter().find(|m| d.join(m).symlink_metadata().is_ok());
        let known = DISPOSABLE.iter().any(|k| name == *k);
        let note = match odd {
            Some(odd) => format!("Contains '{odd}': it looks like a working install, not a cache. Something may depend on it."),
            None if known => "Its app rebuilds or downloads this again.".into(),
            None => "Not a cache this tool knows. Cache folders should be disposable, but look inside first.".into(),
        };
        let level = if known && odd.is_none() { COST } else { REVIEW };
        sink.add(Item::new("App caches", format!("~/.cache/{}", base(&d)), level, note).paths(vec![d.clone()]).watch(&[&d]));
    }
    sink.add(Item::new("App caches", "Thumbnails", SAFE, "The file manager draws them again when needed.")
             .paths(dirs(&[".cache/thumbnails"])));
}

pub fn graphics(sink: &Sink) {
    sink.add(Item::new("Graphics", "NVIDIA shader cache", COST, "Compiled shaders for the MX330. Games and CUDA programs \
             stutter or start slowly once while it is rebuilt.").paths(dirs(&[".cache/nvidia", ".nv"])));
    sink.add(Item::new("Graphics", "Mesa shader cache", COST, "Compiled shaders for the Intel GPU, which draws the desktop. \
             Rebuilt on use.").paths(contents(&existing(&h(".cache"), "mesa_shader_cache*"))));
    let steam = h(".local/share/Steam");
    sink.add(Item::new("Graphics", "Steam shader cache", COST, "Per-game shaders. Steam downloads or compiles them again.")
             .paths(contents(&[steam.join("steamapps/shadercache")])).watch(&[&steam]));
    sink.add(Item::new("Graphics", "Steam logs and web cache", SAFE, "Logs, crash dumps and store page cache. Games are \
             untouched.").paths(contents(&["logs", "dumps", "appcache/httpcache", "config/htmlcache/Cache"].map(|d| steam.join(d))))
             .watch(&[&steam]));

    // Prefixes hold saves. Ids of 2^31 and up are non-Steam games added by hand; they never have a manifest.
    let lib = steam.join("steamapps");
    if lib.join("compatdata").is_dir() {
        let orphan = |p: &PathBuf| {
            let id = engine::name(p).to_string_lossy();
            id.bytes().all(|b| b.is_ascii_digit()) && id.parse::<u64>().is_ok_and(|n| 0 < n && n < 1 << 31)
                && !lib.join(format!("appmanifest_{id}.acf")).exists()
        };
        let orphans = existing(&lib, "compatdata/*").into_iter().filter(orphan).collect();
        sink.add(Item::new("Graphics", "Proton data of removed games", RISKY, "Windows folders of Steam games that are not \
                 installed here. SAVES that are not in Steam Cloud are lost.").paths(orphans).watch(&[&steam]));
    }
}

pub fn developer(sink: &Sink) {
    let dev = |name: &str, level, note: &str| Item::new("Developer", name, level, note);
    if which("uv") && h(".cache/uv").is_dir() {
        sink.sized(dev("uv cache", COST, "Downloaded again on the next install. The size leaves out files that your \
                       virtualenvs still share, because deleting those frees nothing.").cmd(&["uv", "cache", "clean"]),
                   || measure(&[h(".cache/uv")], None));
    }
    let again = "Downloaded again if needed.";
    let some = |list: &[&str]| below(home(), list);
    sink.add(dev("pip cache", SAFE, again).paths(dirs(&[".cache/pip"])));
    sink.add(dev("npm cache and logs", SAFE, again).paths(some(&[".npm/_cacache", ".npm/_logs", ".npm/_npx"])));
    sink.add(dev("Yarn cache", SAFE, again).paths(dirs(&[".cache/yarn"])));
    sink.add(dev("Arduino downloads and builds", SAFE, "Installer archives of cores you already have, plus build cache. \
                 Boards and libraries stay installed.").paths(dirs(&[".arduino15/staging", ".cache/arduino"])));
    sink.add(dev("PlatformIO / ESP-IDF downloads", SAFE, "Installer archives only.")
             .paths(dirs(&[".platformio/.cache", ".espressif/dist"])));
    sink.add(dev("Cargo registry cache", SAFE, "Crates are downloaded again if needed.")
             .paths(some(&[".cargo/registry/cache", ".cargo/registry/src", ".cargo/git/checkouts"])));
    sink.add(dev("Gradle caches", COST, "Next Android/Java build re-downloads its dependencies.")
             .paths(some(&[".gradle/caches", ".gradle/daemon"])).watch(&[&h(".gradle")]));
    if which("go") {
        sink.sized(dev("Go build and module cache", COST, "Downloaded and rebuilt when needed.")
                   .cmd(&["go", "clean", "-cache", "-modcache"]), || measure(&[h(".cache/go-build"), h("go/pkg/mod")], None));
    }
    if which("pnpm") {
        sink.add(dev("pnpm unused packages", SAFE, "Only packages no project uses.").cmd(&["pnpm", "store", "prune"]));
    }
    if which("docker") {
        sink.add(dev("Docker unused data", COST, "Stopped containers, dangling images, unused networks and build cache. \
                     Volumes and tagged images are kept.").cmd(&["docker", "system", "prune"]));
    }
    if which("podman") {
        sink.add(dev("Podman unused data", COST, "Stopped containers and dangling images. Volumes are kept.")
                 .cmd(&["podman", "system", "prune"]));
    }
    for (tool, title) in [("docker", "Docker"), ("podman", "Podman")] {
        if which(tool) {
            sink.add(dev(&format!("{title}: all images and volumes"), EXTREME, "Everything no running container uses, \
                         INCLUDING VOLUMES, which hold databases and other data.")
                     .cmd(&[tool, "system", "prune", "--all", "--volumes"]));
        }
    }
    sink.add(dev("AI model downloads", REVIEW, "Hugging Face, PyTorch and Ollama models. Large to download again.")
             .paths(some(&[".cache/huggingface", ".cache/torch", ".ollama/models"])));
    let mut versions = existing(&h(".local/share/claude/versions"), "*");
    versions.sort_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
    versions.truncate(versions.len().saturating_sub(2));
    match realpath(&h(".local/bin/claude")) {
        Ok(active) => versions.retain(|p| *p != active),
        Err(_) => versions.clear(),
    }
    sink.add(dev("Old Claude Code versions", COST, "Keeps the active version, the one before it, and any that is running.")
             .paths(versions).recheck(Recheck::NotOpen));
}

pub fn personal(sink: &Sink, opened: &Opened) {
    let files = dirs(&[".local/share/Trash/files"]);
    let top = names(&files[..files.len().min(4)]) + if files.len() > 4 { " ..." } else { "" };
    let title = format!("Trash ({} items)", files.len());
    let mut all = files;
    all.extend(dirs(&[".local/share/Trash/info", ".local/share/Trash/expunged"]));
    sink.add(Item::new("Yours", title, REVIEW, format!("Gone for good once emptied. Contains: {top}")).paths(all));

    let downloads = engine::user_dirs().into_iter().find(|d| d.as_os_str().as_bytes().ends_with(b"Downloads"))
        .unwrap_or_else(|| h("Downloads"));
    let old: Vec<PathBuf> = contents(&[downloads]).into_iter().filter(|p| {
        let name = engine::name(p).to_string_lossy().to_lowercase();
        INSTALLERS.iter().any(|e| name.ends_with(e)) && p.metadata().is_ok_and(|m| {
            use std::os::unix::fs::MetadataExt;
            m.is_file() && sys::now() - m.mtime() as f64 > INSTALLER_DAYS * 86400.0
        })
    }).collect();
    sink.add(Item::new("Yours", format!("Old installers in Downloads ({})", old.len()), REVIEW,
                       format!("Older than {INSTALLER_DAYS} days: {}", names(&old[..old.len().min(4)]))).paths(old));

    std::thread::scope(|s| {
        s.spawn(|| {
            let list = if which("flatpak") { out(&["flatpak", "list", "--app", "--columns=application"]) } else { "".into() };
            let now: Vec<&str> = list.split_whitespace().collect();
            if now.is_empty() {
                return; // an empty answer means flatpak failed, not that every app is gone
            }
            let left: Vec<PathBuf> = dirs(&[".var/app"]).into_iter()
                .filter(|p| !now.iter().any(|a| engine::name(p) == *a)).collect();
            let mut i = Item::new("Yours", format!("Data of removed Flatpak apps ({})", left.len()), REVIEW,
                                  format!("Settings, logins and files of apps you uninstalled: {}", names(&left[..left.len().min(5)])));
            i.watch = left.clone();
            sink.add(i.paths(left));
        });
        let temp = contents(&engine::TEMP_ROOTS.map(PathBuf::from)).into_par_iter()
            .filter(|p| stale(p, TEMP_DAYS, opened)).collect();
        sink.add(Item::new("Yours", format!("Temp files over {TEMP_DAYS} days old"), SAFE, "Your own leftovers in /tmp and \
                 /var/tmp that nothing has open and nothing has changed since.").paths(temp).recheck(Recheck::Stale));
    });
    sink.add(Item::new("Yours", "Old session logs", SAFE, "X session error logs from earlier logins.")
             .paths(below(home(), &[".xsession-errors.old", ".local/share/xorg/*.old"])));
}

// ------------------------------------------------------------------ system (needs sudo)

const ROTATED: &str = r".*\.(gz|xz|old|[0-9]+)";

pub fn rotated(name: &[u8]) -> bool {
    let mut parts = name.rsplitn(2, |&b| b == b'.');
    let end = parts.next().unwrap_or_default();
    parts.next().is_some() && (matches!(end, b"gz" | b"xz" | b"old") || (!end.is_empty() && end.iter().all(u8::is_ascii_digit)))
}

fn dpkg(patterns: &[&str]) -> BTreeMap<String, u64> {
    let mut argv = vec!["dpkg-query", "-W", "-f=${db:Status-Abbrev} ${Package} ${Installed-Size}\n"];
    argv.extend(patterns);
    out(&argv).lines().filter_map(|l| match l.split_whitespace().collect::<Vec<_>>()[..] {
        ["ii", name, kib] => Some((name.to_string(), kib.parse::<u64>().ok()? * 1024)),
        _ => None,
    }).collect()
}

/// (removed, installed) package names if apt-get were run with these arguments.
fn simulate(args: &[&str]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut argv = vec!["apt-get", "-s"];
    argv.extend(args);
    parse_simulation(&out(&argv))
}

pub fn parse_simulation(text: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let grab = |verbs: &[&str]| text.lines().filter_map(|l| {
        let (verb, rest) = l.split_once(' ')?;
        let name = rest.split_whitespace().next().filter(|_| !rest.starts_with(char::is_whitespace))?;
        verbs.contains(&verb).then(|| name.split(':').next().unwrap().to_string())
    }).collect();
    (grab(&["Remv", "Purg"]), grab(&["Inst"]))
}

/// "7.0.0-44" from "linux-image-[unsigned-]7.0.0-44-generic".
fn image_version(package: &str) -> Option<&str> {
    let rest = package.strip_prefix("linux-image-")?;
    let rest = rest.strip_prefix("unsigned-").unwrap_or(rest);
    let (version, flavour) = rest.rsplit_once('-')?;
    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    let number = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (abc, build) = version.split_once('-')?;
    (word(flavour) && number(build) && abc.split('.').count() == 3 && abc.split('.').all(number)).then_some(version)
}

/// Does the package name contain "-<version>" that is not just the start of a longer number?
fn has_version(package: &str, version: &str) -> bool {
    let want = format!("-{version}");
    package.match_indices(&want).any(|(at, _)| !package[at + want.len()..].starts_with(|c: char| c.is_ascii_digit()))
}

/// Packages of kernels that are neither running nor among the `keep` newest.
pub fn old_kernels<S: AsRef<str>>(installed: &[S], running: &str, keep: usize) -> (Vec<String>, Vec<String>) {
    let mut found: Vec<&str> = installed.iter().filter_map(|p| image_version(p.as_ref())).collect();
    found.sort_by_key(|v| v.split(['.', '-']).map(|n| n.parse().unwrap_or(u64::MAX)).collect::<Vec<u64>>());
    found.dedup();
    let Some(current) = found.iter().copied().find(|v| running.strip_prefix(v).is_some_and(|r| r.starts_with('-'))) else {
        return (vec![], vec![]); // a kernel we cannot identify is running: touch nothing
    };
    found.truncate(found.len().saturating_sub(keep));
    let old: Vec<String> = found.into_iter().filter(|v| *v != current).map(String::from).collect();
    let mut packages: Vec<String> = installed.iter().map(|p| p.as_ref().to_string())
        .filter(|p| old.iter().any(|v| has_version(p, v))).collect();
    packages.sort();
    (old, packages)
}

const FALLBACK: &str = "Keeps only the running and the newest kernel. If that is the same one and it stops booting, YOU NEED \
                        A USB STICK to repair the PC.";

pub fn system(sink: &Sink) {
    let sys = |name: &str, level, note: &str| Item::new("System", name, level, note);
    let vacuum = |n: u64| format!("--vacuum-size={}M", n / MIB);
    std::thread::scope(|s| {
        s.spawn(|| filesystem(sink));
        s.spawn(|| {
            let size = measure(&["/var/log/journal"], None);
            sink.add(sys("System journal over 200 MB", SAFE, "Keeps the newest 200 MB of logs.")
                     .cmd(&["sudo", "journalctl", "--rotate", &vacuum(JOURNAL_KEEP)]).size(size.saturating_sub(JOURNAL_KEEP)));
            sink.add(sys("System journal over 50 MB", REVIEW, "Keeps only the newest 50 MB: too little to look into an older \
                         freeze or crash.").cmd(&["sudo", "journalctl", "--rotate", &vacuum(JOURNAL_MIN)])
                     .size(size.min(JOURNAL_KEEP).saturating_sub(JOURNAL_MIN)));
        });
        s.spawn(|| orphans(sink));
        s.spawn(|| kernels(sink));
        s.spawn(|| {
            let list = if which("snap") { out(&["snap", "list", "--all"]) } else { "".into() };
            let rows: Vec<Vec<&str>> = list.lines().filter(|l| l.contains("disabled"))
                .map(|l| l.split_whitespace().collect()).filter(|r: &Vec<&str>| r.len() > 2).collect();
            if rows.is_empty() {
                return;
            }
            let mut i = sys(&format!("Old snap revisions ({})", rows.len()), SAFE, "Superseded versions that snapd keeps for \
                            rollback.");
            for r in &rows {
                i = i.cmd(&["sudo", "snap", "remove", r[0], &format!("--revision={}", r[2])]);
            }
            let files: Vec<String> = rows.iter().map(|r| format!("/var/lib/snapd/snaps/{}_{}.snap", r[0], r[2])).collect();
            sink.sized(i, move || measure(&files, None));
        });

        sink.sized(sys("APT package archives", SAFE, "Installers of packages that are already installed.")
                   .cmd(&["sudo", "apt-get", "clean"]),
                   || measure(&below(Path::new("/var/cache/apt"), &["archives/*.deb", "archives/partial/*", "*.bin"]), None));
        sink.sized(sys("APT package lists", COST, "Update Manager downloads them again at its next refresh (or run sudo apt \
                       update). Until then nothing new can be installed.")
                   .cmd(&["sudo", "find", "/var/lib/apt/lists", "-xdev", "-type", "f", "!", "-name", "lock", "-delete"]),
                   || measure(&["/var/lib/apt/lists"], Some(|_, n, _| n != b"lock")));
        sink.sized(sys("Rotated logs", COST, "Older, already archived logs in /var/log. Current logs stay.")
                   .cmd(&["sudo", "find", "/var/log", "-xdev", "-regextype", "posix-extended", "-type", "f", "!", "-path",
                          "/var/log/journal/*", "-regex", ROTATED, "-delete"]),
                   || measure(&["/var/log"], Some(|d, n, _| rotated(n) && !Path::new(std::ffi::OsStr::from_bytes(d))
                                                                             .starts_with("/var/log/journal"))));
        let core = existing(Path::new("/var/lib/systemd/coredump"), "core.*");
        let who: BTreeSet<String> = core.iter().filter_map(|p| base(p).split('.').nth(1).map(String::from)).collect();
        let who: Vec<String> = who.into_iter().take(8).collect();
        let mut i = sys("Crash dumps", COST, &format!("Memory images of crashed programs, only useful for debugging. From: {}",
                                                     who.join(", ")));
        for d in ["/var/lib/systemd/coredump", "/var/crash"] {
            if Path::new(d).is_dir() {
                i = i.cmd(&["sudo", "find", d, "-xdev", "-mindepth", "1", "-type", "f", "-delete"]);
            }
        }
        let dumps = [core, existing(Path::new("/var/crash"), "*")].concat();
        sink.sized(i, move || measure(&dumps, None));
        let mut i = sys("Failed initramfs builds", SAFE, "Left in /var/tmp when a kernel update was interrupted. Only those \
                        older than a day.")
            .cmd(&["sudo", "find", "/var/tmp", "-mindepth", "1", "-maxdepth", "1", "-name", "mkinitramfs*", "-user", "root",
                   "-mmin", "+1440", "-exec", "rm", "-rf", "--one-file-system", "--", "{}", "+"]);
        i.busy = out(&["ps", "-eo", "comm="]).split_whitespace()
            .any(|c| ["update-initramfs", "mkinitramfs", "dpkg"].contains(&c));
        sink.sized(i, || measure(&existing(Path::new("/var/tmp"), "mkinitramfs*"), None));
        if which("flatpak") {
            sink.add(sys("Unused Flatpak runtimes", SAFE, "Runtimes no app needs, such as those for an old NVIDIA driver. \
                         flatpak lists them and asks first.").cmd(&["flatpak", "uninstall", "--unused"]));
        }
    });
}

fn orphans(sink: &Sink) {
    let (removed, _) = simulate(&["autoremove"]);
    if removed.is_empty() {
        return;
    }
    let removed: Vec<&str> = removed.iter().map(String::as_str).collect();
    let vital: Vec<&str> = removed.iter().copied().filter(|p| ["nvidia-", "cinnamon", "mint-meta", "xorg", "xserver",
        "network-manager", "grub", "linux-"].iter().any(|v| p.starts_with(v))).collect();
    let six = |l: &[&str]| l[..l.len().min(6)].join(", ");
    let note = if vital.is_empty() { format!("No longer needed by anything installed: {}", six(&removed)) }
               else { format!("LOOK CLOSELY, this includes: {}", six(&vital)) };
    sink.add(Item::new("System", format!("Orphaned packages ({})", removed.len()), if vital.is_empty() { COST } else { REVIEW },
                       note + ". apt asks again.").cmd(&["sudo", "apt-get", "autoremove"]).size(dpkg(&removed).values().sum()));
}

fn kernels(sink: &Sink) {
    let installed = dpkg(&["linux-*"]);
    let list: Vec<&String> = installed.keys().collect();
    let running = sys::kernel();
    let offer = |(versions, packages): (Vec<String>, Vec<String>), level, title: &str, note: &str| {
        let purge: Vec<&str> = std::iter::once("purge").chain(packages.iter().map(String::as_str)).collect();
        let (gone, added) = simulate(&purge);
        // if apt would remove or install anything else, the item is not offered
        if gone.is_empty() || !gone.iter().all(|g| packages.contains(g)) || !added.is_empty() {
            return;
        }
        let boot: Vec<PathBuf> = versions.iter().flat_map(|v| engine::glob(Path::new("/boot"), &format!("*-{v}-*"))).collect();
        let size = packages.iter().map(|p| installed[p]).sum::<u64>() + measure(&boot, None);
        sink.add(Item::new("System", format!("{title}: {}", versions.join(", ")), level, format!("{note} apt asks again."))
                 .cmd(&[&["sudo", "apt-get"][..], &purge].concat()).size(size));
    };
    let (two, one) = (old_kernels(&list, &running, 2), old_kernels(&list, &running, 1));
    std::thread::scope(|s| {
        let differs = one.1 != two.1;
        if !two.1.is_empty() {
            s.spawn(|| offer(two, REVIEW, "Old kernels", "Keeps the running kernel and the two newest. Remove only if the \
                             current one works well."));
        }
        if !one.1.is_empty() && differs {
            offer(one, EXTREME, "Fallback kernels too", FALLBACK);
        }
    });
}

/// Language codes in the output of `locale -a` and the like: two or three small letters before _ . @ : or a space.
pub fn language_codes(text: &str) -> BTreeSet<String> {
    let b = text.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 128;
    let mut codes = BTreeSet::new();
    for i in (0..b.len()).filter(|&i| i == 0 || !word(b[i - 1])) {
        let n = b[i..].iter().take_while(|c| c.is_ascii_lowercase()).count();
        let ends = b.get(i + n).is_none_or(|c| matches!(c, b'_' | b'.' | b'@' | b':') || c.is_ascii_whitespace());
        if (n == 2 || n == 3) && ends {
            codes.insert(text[i..i + n].to_string());
        }
    }
    codes
}

/// Space that is taken without any junk file: reserved blocks, translations, documentation.
pub fn filesystem(sink: &Sink) {
    let fs = sys::disk(Path::new("/"));
    let src = out(&["findmnt", "-no", "SOURCE,FSTYPE", "/"]);
    if let [dev, "ext4"] = src.split_whitespace().collect::<Vec<_>>()[..] {
        if dev.starts_with("/dev/") && sys::which_in("tune2fs", "/usr/sbin:/sbin") {
            let spare = fs.held.saturating_sub(fs.total / 100);
            sink.add(Item::new("System", "Space reserved for root", RISKY, format!("ext4 keeps 5% that only root may fill, so \
                     the system still works on a full disk. This lowers it to 1%. Deletes nothing. Undo: sudo tune2fs -m 5 {dev}"))
                     .cmd(&["sudo", "tune2fs", "-m", "1", dev]).size(if spare > 512 * MIB { spare } else { 0 }));
        }
    }

    let env = |v| std::env::var(v).unwrap_or_default();
    let mut keep = language_codes(&format!("{}\n{}\n{}", out(&["locale", "-a"]), env("LANG"), env("LANGUAGE")));
    keep.extend(["en".into(), "C".into()]);
    let dirs = ["/usr/share/locale", "/usr/share/help"];
    let mut cmd = vec!["sudo", "find", dirs[0], dirs[1], "-xdev", "-mindepth", "1", "-maxdepth", "1", "-type", "d"];
    let patterns: Vec<String> = keep.iter().flat_map(|k| [k.clone(), format!("{k}_*"), format!("{k}@*")]).collect();
    patterns.iter().for_each(|p| cmd.extend(["!", "-name", p]));
    cmd.extend(["-exec", "rm", "-rf", "--", "{}", "+"]);
    let note = format!("Keeps {}. Changes files that belong to packages; updates bring some back, and adding a language later \
                        means reinstalling packages.", keep.iter().filter(|k| *k != "C").cloned().collect::<Vec<_>>().join(", "));
    let item = Item::new("System", "Translations you do not use", EXTREME, note).cmd(&cmd);
    sink.sized(item, move || {
        let mine = |n: &[u8]| keep.iter().any(|k| n.strip_prefix(k.as_bytes())
                                                   .is_some_and(|r| r.is_empty() || r[0] == b'_' || r[0] == b'@'));
        let gone: Vec<PathBuf> = contents(&dirs.map(PathBuf::from)).into_iter()
            .filter(|p| p.is_dir() && !mine(engine::name(p).as_bytes())).collect();
        measure(&gone, None)
    });
    sink.sized(Item::new("System", "Package documentation", EXTREME, "Everything in /usr/share/doc except licences. Man pages \
               stay. Only reinstalling packages brings it back.")
               .cmd(&["sudo", "find", "/usr/share/doc", "-xdev", "-type", "f", "!", "-name", "copyright", "-delete"]),
               || measure(&["/usr/share/doc"], Some(|_, n, link| n != b"copyright" && !link)));
}

/// Find everything, calling `add` as results arrive. Items with nothing to free are dropped.
/// Every source runs on its own thread; sizes are measured on the thread pool.
pub fn scan(add: &(dyn Fn(Item) + Sync)) -> Result<(), String> {
    let (opened, running) = std::thread::scope(|s| {
        let ps = s.spawn(|| if which("flatpak") { out(&["flatpak", "ps", "--columns=application"]) } else { "".into() });
        (open_paths(), ps.join().unwrap_or_default())
    });
    let finish = |mut i: Item, size: Option<Sizer>| {
        i.size = size.map(|s| s()).or(i.size);
        if !i.paths.is_empty() {
            i.size = Some(measure(&i.paths, None));
        }
        if i.size == Some(0) || (i.paths.is_empty() && i.cmds.is_empty() && i.compact.is_empty()) {
            return;
        }
        i.busy |= (!i.app.is_empty() && running.split_whitespace().any(|a| a == i.app)) || in_use(&i.watch, &opened);
        add(i);
    };
    let sources: [(&str, &(dyn Fn(&Sink) + Sync)); 7] = [("browsers", &browsers), ("databases", &databases), ("apps", &apps),
        ("graphics", &graphics), ("developer", &developer), ("personal", &|s| personal(s, &opened)), ("system", &system)];
    let finish = &finish;
    std::thread::scope(|s| {
        let running: Vec<_> = sources.iter().map(|(name, source)| (name, s.spawn(move || {
            rayon::in_place_scope(|pool| {
                let (tx, rx) = std::sync::mpsc::channel::<(Item, Option<Sizer>)>();
                let tx = Mutex::new(tx);
                std::thread::scope(|t| {
                    t.spawn(move || source(&Sink(&|i, n| { let _ = tx.lock().unwrap().send((i, n)); })));
                    for (i, n) in rx {
                        pool.spawn(move |_| finish(i, n));
                    }
                });
            })
        }))).collect();
        let bad: Vec<&str> = running.into_iter().filter_map(|(name, t)| t.join().err().map(|_| *name)).collect();
        if bad.is_empty() { Ok(()) } else { Err(format!("could not finish: {}", bad.join(", "))) }
    })
}

pub fn still_busy(i: &Item) -> bool {
    (!i.app.is_empty() && out(&["flatpak", "ps", "--columns=application"]).split_whitespace().any(|a| a == i.app))
        || (!i.watch.is_empty() && in_use(&i.watch, &open_paths()))
}

pub fn report(items: &mut [Item], mode: usize) -> String {
    items.sort_by(|a, b| b.size.unwrap_or(0).cmp(&a.size.unwrap_or(0)).then_with(|| (a.group, &a.name).cmp(&(b.group, &b.name))));
    items.iter().filter(|i| i.level < mode).map(|i| format!("{:>8}  {:<7} {}: {}\n", i.size.map_or("?".into(), human),
        if i.busy { "in use" } else { LEVELS[i.level] }, i.group, engine::clean(&i.name))).collect()
}
