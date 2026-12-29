//! Safety tests, in a throwaway home folder below $TMPDIR. The first part is the Python suite; the second part
//! covers what threads, raw file descriptors and arbitrary file names make possible.
use crate::catalog::{self, collect, Item, RISKY};
use crate::dups::{Duplicates, Group};
use crate::engine::{self, delete, guard, h, home, inside, measure, stale, Opened, Refuse};
use crate::tree::{scan, Progress, Tree};
use crate::tui::{self, App, Input, Pick};
use crate::{cli, dups, fsx, sys, treemap};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

static TMP: OnceLock<PathBuf> = OnceLock::new();
static ONE: Mutex<()> = Mutex::new(());

extern "C" fn sweep() {
    if let Some(t) = TMP.get().filter(|t| t.to_string_lossy().contains("cleanmaster-test-")) {
        let _ = fs::remove_dir_all(t);
    }
}

fn tmp() -> &'static Path {
    TMP.get_or_init(|| {
        if let Some(t) = std::env::var_os("CLEANMASTER_TEST_INNER") {
            return t.into(); // the outer test owns it
        }
        let t = std::env::temp_dir().canonicalize().unwrap().join(format!("cleanmaster-test-{}", std::process::id()));
        fs::create_dir_all(t.join("home")).unwrap();
        std::env::set_var("HOME", t.join("home"));
        std::env::remove_var("XDG_DATA_HOME");
        assert_eq!(home(), t.join("home"));
        unsafe { libc::atexit(sweep) };
        t
    })
}

/// The tests share one home folder, so they run one at a time.
fn start() -> MutexGuard<'static, ()> {
    let g = ONE.lock().unwrap_or_else(|e| e.into_inner());
    tmp();
    g
}

fn put(path: PathBuf, data: &[u8]) -> PathBuf {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, data).unwrap();
    path
}

fn make(rel: &str) -> PathBuf {
    put(h(rel), b"x")
}

fn fresh(rel: &str) -> PathBuf {
    let _ = fs::remove_dir_all(h(rel));
    fs::create_dir_all(h(rel)).unwrap();
    h(rel)
}

fn there(p: impl AsRef<Path>) -> bool {
    p.as_ref().symlink_metadata().is_ok()
}

fn ls(p: impl AsRef<Path>) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(p).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

fn found() -> HashMap<String, Item> {
    [collect(catalog::browsers), collect(catalog::apps), collect(catalog::graphics), collect(catalog::developer)]
        .into_iter().flatten().map(|i| (i.name.clone(), i)).collect()
}

fn walk(root: &Path) -> Tree {
    scan(root, &Progress::default()).unwrap()
}

fn du(p: &Path) -> u64 {
    let o = Command::new("du").args(["-s", "-B1"]).arg(p).output().unwrap();
    String::from_utf8(o.stdout).unwrap().split_whitespace().next().unwrap().parse().unwrap()
}

fn noise(n: usize) -> Vec<u8> {
    let mut v = vec![0; n];
    std::io::Read::read_exact(&mut fs::File::open("/dev/urandom").unwrap(), &mut v).unwrap();
    v
}

fn duplicates(root: &Path) -> Vec<Group> {
    let d = Duplicates::default();
    d.run(Duplicates::candidates(&walk(root)));
    d.groups.into_inner().unwrap()
}

fn refused(p: impl AsRef<Path>) {
    let p = p.as_ref();
    assert!(matches!(guard(p), Err(Refuse::Refused(_))), "{p:?} was accepted");
    assert!(!delete(p).is_empty());
    assert!(there(p));
}

// ================================================================ the Python suite

#[test]
fn protected_places() {
    let _g = start();
    for f in ["Documents/a", ".ssh/id", ".config/x/y", ".local/share/keyrings/k"] {
        make(f);
    }
    for p in ["", "Documents", ".ssh", ".ssh/id", ".config", ".local", ".local/share", ".local/share/keyrings/k"] {
        refused(h(p));
    }
    for p in ["/", "/usr/bin/env", "/tmp", "/home", "/etc/passwd"] {
        refused(p);
    }
    refused(h("../"));
    refused(h("Documents/../.ssh/id"));
}

#[test]
fn symlink_is_removed_but_not_followed() {
    let _g = start();
    let victim = put(tmp().join("victim/keep"), b"x");
    make("d/file");
    symlink(victim.parent().unwrap(), h("d/link")).unwrap();
    symlink(victim.parent().unwrap(), h("toplink")).unwrap();
    assert!(delete(&h("d")).is_empty());
    assert!(delete(&h("toplink")).is_empty());
    assert!(victim.exists() && !there(h("d")) && !there(h("toplink")));
}

#[test]
fn path_through_symlink_out_of_home() {
    let _g = start();
    symlink("/usr", h("sneaky")).unwrap();
    refused(h("sneaky/bin"));
    fs::remove_file(h("sneaky")).unwrap();
}

#[test]
fn symlinked_cache_folder_is_ignored() {
    let _g = start();
    make("elsewhere/precious");
    let _ = fs::remove_dir_all(h(".cache/pip"));
    fs::create_dir_all(h(".cache")).unwrap();
    symlink(h("elsewhere"), h(".cache/pip")).unwrap();
    assert!(found()["pip cache"].paths.is_empty());
    fs::remove_file(h(".cache/pip")).unwrap();
}

#[test]
fn shared_hardlinks_free_nothing() {
    let _g = start();
    let a = put(h("m/a"), &[b'x'; 100_000]);
    fs::create_dir_all(h("other")).unwrap();
    fs::hard_link(a, h("other/b")).unwrap();
    assert!(measure(&[h("m")], None) < 50_000);
    assert!(measure(&[h("m"), h("other")], None) > 90_000);
}

#[test]
fn stale_files() {
    let _g = start();
    let p = put(h("old"), b"");
    fs::File::options().write(true).open(&p).unwrap().set_modified(std::time::UNIX_EPOCH).unwrap();
    let none = Opened::new();
    assert!(!stale(&p, 3.0, &none)); // old mtime but created just now
    assert!(stale(&p, -1.0, &none));
    assert!(!stale(&p, -1.0, &Opened::from([p.clone()]))); // open somewhere
    let d = fresh("stale-dir");
    assert!(stale(&d, -1.0, &none));
    let _live = std::os::unix::net::UnixListener::bind(d.join("sock")).unwrap();
    assert!(!stale(&d, -1.0, &none));
}

#[test]
fn browser_keeps_logins() {
    let _g = start();
    let base = ".config/BraveSoftware/Brave-Browser/Default/";
    for f in ["Login Data", "Cookies", "History", "Bookmarks", "Cache/d", "Code Cache/d"] {
        make(&format!("{base}{f}"));
    }
    let item = found().remove("Brave cache").unwrap();
    assert_eq!(item.paths.len(), 2);
    for p in item.paths {
        assert!(delete(&p).is_empty());
    }
    assert_eq!(ls(h(base)), ["Bookmarks", "Cookies", "History", "Login Data"]);
}

#[test]
fn open_profile_is_busy() {
    let _g = start();
    let p = make(".config/BraveSoftware/Brave-Browser/Default/Cookies");
    let f = fs::File::open(p).unwrap();
    assert!(catalog::still_busy(&found()["Brave cache"]));
    drop(f);
    assert!(!catalog::still_busy(&found()["Brave cache"]));
}

#[test]
fn unknown_cache_needs_review() {
    let _g = start();
    for f in ["some_env/pyvenv.cfg", "whatever/f", "fontconfig/f"] {
        make(&format!(".cache/{f}"));
    }
    let f = found();
    assert_eq!(["some_env", "whatever", "fontconfig"].map(|n| f[&format!("~/.cache/{n}")].level), [2, 2, 1]);
}

#[test]
fn kernels() {
    let pk = |vs: &[&str]| -> Vec<String> {
        vs.iter().map(|v| format!("linux-image-{v}-generic")).chain(vs.iter().map(|v| format!("linux-modules-{v}-generic")))
            .chain(["linux-generic-hwe-24.04".into(), "linux-firmware".into()]).collect()
    };
    let three = pk(&["6.14.0-37", "7.0.0-9", "7.0.0-44"]);
    let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(catalog::old_kernels(&three, "7.0.0-44-generic", 2),
               (owned(&["6.14.0-37"]), owned(&["linux-image-6.14.0-37-generic", "linux-modules-6.14.0-37-generic"])));
    assert_eq!(catalog::old_kernels(&three, "6.14.0-37-generic", 2), (vec![], vec![]));
    assert_eq!(catalog::old_kernels(&three, "6.99.0-custom", 2), (vec![], vec![]));
    assert_eq!(catalog::old_kernels(&three, "7.0.0-4-generic", 2), (vec![], vec![]));
    assert_eq!(catalog::old_kernels(&pk(&["7.0.0-4", "7.0.0-43", "7.0.0-44"]), "7.0.0-44-generic", 2).1,
               ["linux-image-7.0.0-4-generic", "linux-modules-7.0.0-4-generic"]);
}

#[test]
fn claude_versions() {
    let _g = start();
    for n in 0..4 {
        let p = make(&format!(".local/share/claude/versions/{n}"));
        let when = std::time::UNIX_EPOCH + Duration::from_secs(n + 1);
        fs::File::options().write(true).open(p).unwrap().set_modified(when).unwrap();
    }
    fs::create_dir_all(h(".local/bin")).unwrap();
    symlink(h(".local/share/claude/versions/0"), h(".local/bin/claude")).unwrap();
    assert_eq!(found()["Old Claude Code versions"].paths, [h(".local/share/claude/versions/1")]);
}

#[test]
fn log_pattern() {
    for (f, yes) in [("syslog.1", true), ("a.log.2.gz", true), ("Xorg.0.log.old", true), ("syslog", false),
                     ("Xorg.0.log", false), ("gz", false), ("a.", false)] {
        assert_eq!(catalog::rotated(f.as_bytes()), yes, "{f}");
    }
}

fn run_replaced(cmd: &[String], from: &str, to: &Path) {
    assert_eq!(cmd[0], "sudo");
    let args: Vec<String> = cmd[1..].iter().map(|c| c.replace(from, to.to_str().unwrap())).collect();
    assert_eq!(args[0], "find");
    assert!(args.iter().filter(|a| a.starts_with('/')).all(|a| a.starts_with(tmp().to_str().unwrap())), "{args:?}");
    assert!(Command::new(&args[0]).args(&args[1..]).status().unwrap().success());
}

#[test]
fn find_command_matches_only_rotated() {
    let _g = start();
    let d = tmp().join("log");
    for f in ["syslog", "syslog.1", "a.gz", "Xorg.0.log", "journal/x.gz"] {
        put(d.join(f), b"x");
    }
    let item = collect(catalog::system).into_iter().find(|i| i.name == "Rotated logs").unwrap();
    run_replaced(&item.cmds[0], "/var/log", &d);
    assert_eq!(ls(&d), ["Xorg.0.log", "journal", "syslog"]);
    assert_eq!(ls(d.join("journal")), ["x.gz"]);
}

#[test]
fn artifacts_need_proof() {
    let _g = start();
    let r = fresh("tree");
    for f in ["js/package.json", "js/node_modules/a/node_modules/b", "notes/node_modules/mine", "photos/build/pic",
              "photos/target/pic", "c/build/CMakeCache.txt", "py/.venv/pyvenv.cfg", ".app/venv/pyvenv.cfg"] {
        put(r.join(f), b"x");
    }
    let got: BTreeSet<PathBuf> = walk(&r).artifacts.into_iter().map(|a| a.0).collect();
    assert_eq!(got, BTreeSet::from(["js/node_modules", "c/build", "py/.venv"].map(|p| r.join(p))));
}

#[test]
fn total_matches_du() {
    let _g = start();
    let r = fresh("tree");
    for n in 0..30 {
        put(r.join(format!("{}/{}/{n}", n % 4, n % 3)), &vec![b'z'; n * 5000]);
    }
    assert_eq!(walk(&r).dirs[0].size + fsx::lstat(&r).unwrap().alloc, du(&r));
}

#[test]
fn duplicates_keep_one_copy() {
    let _g = start();
    let r = fresh("tree");
    let mut a = noise(3 << 20);
    for f in ["a", "b", ".hidden/c"] {
        put(r.join(f), &a);
    }
    a[1 << 20] ^= 1;
    put(r.join("almost"), &a); // same size, same ends
    fs::hard_link(r.join("a"), r.join("hard")).unwrap();
    let groups = duplicates(&r);
    assert_eq!(groups.len(), 1);
    let names: Vec<&OsStr> = groups[0].files.iter().map(|f| engine::name(&f.path)).collect();
    assert!(names.len() == 2 && names.contains(&OsStr::new("a")) && names.contains(&OsStr::new("b")), "{names:?}");

    let mut app = App::idle(&r, false);
    app.tab = 3;
    let (x, y) = (groups[0].files[0].path.clone(), groups[0].files[1].path.clone());
    let d = Duplicates::default();
    *d.groups.lock().unwrap() = groups;
    app.dups = Some(Arc::new(d));
    app.toggle(&Pick::Path(x.clone()));
    app.toggle(&Pick::Path(y.clone()));
    assert_eq!(app.sel[3], HashSet::from([Pick::Path(x.clone())])); // the last copy cannot be picked
    assert_eq!(app.check_dup(&x), Ok(y.clone()));
    fs::write(&y, b"changed").unwrap();
    assert!(app.check_dup(&x).unwrap_err().contains("changed"));
    app.dups.as_ref().unwrap().drop_file(&y);
    assert!(app.check_dup(&x).unwrap_err().contains("no other copy"));
}

#[test]
fn added_game_prefixes_are_never_orphans() {
    let _g = start();
    let s = ".local/share/Steam/steamapps/";
    make(&format!("{s}appmanifest_10.acf"));
    for n in ["10", "20", "2442521149", "99999999999999999999999"] {
        make(&format!("{s}compatdata/{n}/save"));
    }
    let item = &found()["Proton data of removed games"];
    assert_eq!(item.paths, [h(s).join("compatdata/20")]);
    assert_eq!(item.level, RISKY);
}

#[test]
fn mode_hides_and_shortcuts_stay_low() {
    let _g = start();
    let mut app = App::idle(home(), false);
    *app.batch.items.lock().unwrap() = (0..5).map(|n| {
        let mut i = Item::new("System", n.to_string(), n, "");
        (i.paths, i.size) = (vec!["x".into()], Some(5 << 20));
        Arc::new(i)
    }).collect();
    for mode in 1..=5 {
        app.mode = mode;
        assert_eq!(app.visible().iter().map(|i| i.1.level).collect::<Vec<_>>(), (0..mode).collect::<Vec<_>>());
        let rows = app.rows_clean();
        app.key(Input::Char('m'), &rows);
        assert!(app.sel[0].iter().all(|k| [Pick::Item(0), Pick::Item(1)].contains(k)));
    }
    app.sel[0] = HashSet::from([Pick::Item(4)]);
    let rows = app.rows_clean();
    app.key(Input::Char('-'), &rows);
    assert!(app.sel[0].is_empty());
}

#[test]
fn translation_command_keeps_my_languages() {
    let _g = start();
    let d = tmp().join("share");
    for n in ["en", "en_GB", "en@quot", "de", "pt_BR", "eno"] {
        put(d.join(format!("locale/{n}/f")), b"x");
    }
    for f in ["locale/locale.alias", "help/C/f", "help/fr/f"] {
        put(d.join(f), b"x");
    }
    let item = collect(catalog::filesystem).into_iter().find(|i| i.name.starts_with("Translations")).unwrap();
    run_replaced(&item.cmds[0], "/usr/share", &d);
    assert_eq!(ls(d.join("locale")), ["en", "en@quot", "en_GB", "locale.alias"]);
    assert_eq!(ls(d.join("help")), ["C"]);
}

#[test]
fn vacuum_keeps_rows() {
    let _g = start();
    let p = h("t.db");
    let _ = fs::remove_file(&p);
    let con = rusqlite::Connection::open(&p).unwrap();
    con.execute_batch("create table t(x); with recursive n(i) as (select 1 union all select i+1 from n where i<3000) \
                       insert into t select hex(zeroblob(500)) from n; delete from t where rowid > 10;").unwrap();
    drop(con);
    assert!(catalog::unused_pages(&p) > 1 << 20);
    let before = p.metadata().unwrap().len();
    assert_eq!(catalog::vacuum(&p), Vec::<String>::new());
    assert!(p.metadata().unwrap().len() < before / 10);
    let n: i64 = rusqlite::Connection::open(&p).unwrap().query_row("select count(*) from t", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 10);
    assert!(!catalog::vacuum(&h("missing.db")).is_empty() && !there(h("missing.db"))); // never creates a file
}

#[test]
fn link_copy() {
    let _g = start();
    fresh("l");
    let (a, b, c) = (put(h("l/a"), b"same"), put(h("l/b"), b"same"), put(h("l/c"), b"diff"));
    assert!(engine::link_copy(&a, &b).is_empty());
    assert_eq!(a.metadata().unwrap().ino(), b.metadata().unwrap().ino());
    assert!(engine::link_copy(&a, &b).is_empty()); // once more: nothing to do, nothing left behind
    assert!(!engine::link_copy(&a, &c).is_empty());
    assert_eq!(fs::read(c).unwrap(), b"diff");
    assert_eq!(ls(h("l")), ["a", "b", "c"]);
}

#[test]
fn squarify_areas() {
    let sizes = [50, 30, 10, 5, 3, 1, 1];
    let rects = treemap::squarify(&sizes, 0.0, 0.0, 80.0, 40.0);
    assert_eq!(rects.len(), sizes.len());
    for (s, (x, y, w, h)) in sizes.iter().zip(rects) {
        assert!((w * h - *s as f64 * 32.0).abs() < 1e-4);
        assert!(x >= -1e-6 && y >= -1e-6 && x + w <= 80.001 && y + h <= 40.001);
    }
}

#[test]
fn tiles_do_not_overlap_and_can_be_walked() {
    let _g = start();
    let r = fresh("map");
    for n in 0..9 {
        put(r.join(format!("d{n}/f.mp4")), &vec![b'z'; (n + 1) * 400_000]);
    }
    let t = walk(&r);
    let tiles = treemap::Map::new(&t).layout(&t, 0, 0, 3, 100, 30);
    let mut cells = HashSet::new();
    let tops: Vec<_> = tiles.iter().filter(|t| t.depth == 0).collect();
    for t in &tops {
        for x in t.x..t.x + t.w {
            for y in t.y..t.y + t.h {
                assert!(cells.insert((x, y)));
            }
        }
    }
    assert_eq!(cells.len(), 3000);
    let (mut seen, mut todo) = (HashSet::new(), vec![tops[0].path.clone().unwrap()]);
    while let Some(p) = todo.pop() {
        if seen.insert(p.clone()) {
            todo.extend([(1, 0), (-1, 0), (0, 1), (0, -1)].iter().filter_map(|d| treemap::neighbour(&tiles, Some(&p), d.0, d.1)));
        }
    }
    assert_eq!(seen, tops.iter().filter_map(|t| t.path.clone()).collect());
}

#[test]
fn dry_run_changes_nothing() {
    let _g = start();
    let p = make(".cache/pip/x");
    let mut i = Item::new("g", "n", 0, "");
    i.paths = vec![p.clone()];
    i.cmds = vec![vec!["touch".into(), h("ran").to_str().unwrap().into()]];
    i.size = Some(1);
    let items = [Arc::new(i)];
    assert!(tui::run_items(&items, home(), true).is_ok());
    assert!(p.exists() && !h("ran").exists());
    assert!(tui::run_items(&items, home(), false).is_ok());
    assert!(!p.exists() && h("ran").exists());
    let log = fs::read_to_string(engine::state().join("history.log")).unwrap();
    assert!(log.contains("cleaned 'n' (estimated 1 bytes, 0 skipped)"), "{log}");
}

// ================================================================ new with this version

/// Another thread keeps swapping a folder with a symlink to a precious one while it is being deleted.
#[test]
fn swapped_folder_never_leads_the_deletion_away() {
    let _g = start();
    let victim = put(tmp().join("precious/keep"), b"x");
    let stop = AtomicBool::new(false);
    let r = fresh("race");
    let (spot, away) = (r.join("d/sub"), h("race-away"));
    std::thread::scope(|s| {
        s.spawn(|| while !stop.load(Relaxed) {
            if fs::rename(&spot, &away).is_ok() {
                let _ = symlink(victim.parent().unwrap(), &spot);
                std::thread::yield_now();
                let _ = fs::remove_file(&spot);
                let _ = fs::remove_dir_all(&away);
            }
        });
        for _ in 0..1500 {
            let _ = fs::create_dir_all(&spot);
            for f in ["a", "b", "keep"] {
                let _ = fs::write(spot.join(f), b"x");
            }
            delete(&r.join("d"));
            assert!(victim.exists());
        }
        stop.store(true, Relaxed);
    });
    assert_eq!(fs::read(&victim).unwrap(), b"x");
    let _ = fs::remove_dir_all(away);
}

/// The same race with the timing fixed: the folder is swapped between being looked at and being opened.
#[test]
fn folder_swapped_between_look_and_open() {
    let _g = start();
    let victim = put(tmp().join("precious3/keep"), b"x");
    let r = fresh("swapped");
    let look = |p: &Path| fsx::lstat(p).unwrap();
    let run = |seen: &fsx::Stat| {
        let mut errors = vec![];
        let dir = fsx::open_canonical(&r).unwrap();
        engine::remove_dir(&dir, &fsx::cstr(OsStr::new("d")).unwrap(), &r.join("d"), seen, &mut errors);
        assert_eq!(errors.len(), 1, "{errors:?}");
    };
    make("swapped/d/mine");
    let seen = look(&r.join("d"));
    fs::rename(r.join("d"), r.join("moved")).unwrap();
    symlink(victim.parent().unwrap(), r.join("d")).unwrap();
    run(&seen);
    assert!(victim.exists() && r.join("moved/mine").exists());
    // another real folder in its place is not deleted either
    fs::remove_file(r.join("d")).unwrap();
    make("swapped/d/other");
    run(&seen);
    assert!(r.join("d/other").exists());
}

/// The guard said yes, then a folder on the way there became a symlink.
#[test]
fn parent_swapped_after_the_guard() {
    let _g = start();
    let victim = put(tmp().join("precious2/x/keep"), b"x");
    let full = guard(&make("p/x/keep")).unwrap();
    fs::remove_dir_all(h("p")).unwrap();
    symlink(victim.parent().unwrap().parent().unwrap(), h("p")).unwrap();
    let mut errors = vec![];
    engine::delete_guarded(&full, &mut errors);
    engine::delete_guarded(&h("p/x"), &mut errors);
    assert_eq!(errors.len(), 2, "{errors:?}");
    assert!(victim.exists());
    fs::remove_file(h("p")).unwrap();
}

/// Bind mounts and other filesystems: refused by the guard, not entered by the deletion even if the guard missed
/// them, and not counted. Runs again inside a private mount namespace.
#[test]
fn mounts() {
    let _g = start();
    let victim = put(tmp().join("mounted/keep"), &[1; 3 << 20]);
    let r = fresh("mnt");
    for d in ["a/bind", "a/ram"] {
        fs::create_dir_all(r.join(d)).unwrap();
    }
    put(r.join("a/plain"), b"x");
    let me = std::env::current_exe().unwrap();
    let o = Command::new("bwrap").args(["--dev-bind", "/", "/", "--bind"]).arg(victim.parent().unwrap()).arg(r.join("a/bind"))
        .arg("--tmpfs").arg(r.join("a/ram")).arg("--").arg(me)
        .args(["--exact", "tests::mounts_inner", "--ignored", "--nocapture"])
        .env("CLEANMASTER_TEST_INNER", tmp()).output();
    let Ok(o) = o else { return eprintln!("bwrap is not installed: mount test skipped") };
    let text = String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success() && text.contains("1 passed"), "{text}");
    assert_eq!(victim.metadata().unwrap().len(), 3 << 20);
}

#[test]
#[ignore = "started by the test above"]
fn mounts_inner() {
    if std::env::var_os("CLEANMASTER_TEST_INNER").is_none() {
        return;
    }
    let r = h("mnt");
    put(r.join("a/ram/big"), &[1; 2 << 20]);
    refused(r.join("a"));
    refused(r.join("a/bind"));
    refused(r.join("a/ram"));
    let t = walk(&r);
    assert!(t.find(&r.join("a/ram")).is_none()); // another filesystem
    assert!(measure(&[&r], None) < 4 << 20);
    let mut errors = vec![];
    engine::delete_guarded(&r.join("a"), &mut errors);
    assert_eq!(errors.iter().filter(|e| e.contains("something is mounted there")).count(), 2, "{errors:?}");
    assert!(r.join("a/bind/keep").exists() && r.join("a/ram/big").exists() && !r.join("a/plain").exists());
}

#[test]
fn hardlinks_count_once_and_always_the_same() {
    let _g = start();
    let r = fresh("links");
    for n in 0..40 {
        let a = put(r.join(format!("{}/{n}", n % 7)), &vec![n as u8; (1 << 20) + n * 4096]);
        for d in 0..5 {
            let to = r.join(format!("{}/deep/{d}/{n}", (n + d) % 9));
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::hard_link(&a, to).unwrap();
        }
    }
    let view = |t: &Tree| {
        let mut dirs: Vec<_> = (0..t.dirs.len()).map(|i| (t.path(i as u32), t.dirs[i].size)).collect();
        dirs.sort();
        (dirs, t.big.iter().map(|b| b.path.clone()).collect::<Vec<_>>())
    };
    let first = walk(&r);
    assert_eq!(first.big.len(), 40);
    assert_eq!(first.dirs[0].size + fsx::lstat(&r).unwrap().alloc, du(&r));
    assert_eq!(measure(&[&r], None), du(&r));
    for _ in 0..30 {
        assert!(view(&walk(&r)) == view(&first));
    }
}

#[test]
fn names_that_are_not_utf8() {
    let _g = start();
    let r = fresh("bytes");
    let odd = |s: &[u8]| OsString::from_vec(s.to_vec());
    let data = noise(2 << 20);
    let a = put(r.join(odd(b"d\xff\xfe")).join(odd(b"caf\xe9.bin")), &data);
    let b = put(r.join(odd(b"new\nline\x1b[31m")), &data);
    // these two look the same on screen but are different files
    let c = put(h(".cache").join(odd(b"twin\xf0")).join("f"), b"x");
    let d = put(h(".cache").join(odd(b"twin\xf1")).join("f"), b"x");
    let t = walk(&r);
    assert_eq!(t.big.iter().map(|b| &b.path).collect::<HashSet<_>>(), HashSet::from([&a, &b]));
    assert!(t.find(a.parent().unwrap()).is_some());
    let g = duplicates(&r);
    assert_eq!(g[0].files.len(), 2);
    assert_eq!(engine::show(engine::name(&b)), "new?line?[31m");
    assert_eq!(engine::show(engine::name(&a)), "caf?.bin");

    let mut app = App::idle(home(), false);
    let twins: Vec<Item> = collect(catalog::apps).into_iter().filter(|i| i.name == "~/.cache/twin?").collect();
    assert_eq!(twins.len(), 2);
    app.show_small = true;
    *app.batch.items.lock().unwrap() = twins.into_iter().map(Arc::new).collect();
    app.toggle(&Pick::Item(0));
    assert_eq!(app.sel[0].len(), 1); // picking one does not pick its twin
    let picked = app.batch.items.lock().unwrap()[0].clone();
    assert!(tui::run_items(&[picked], home(), false).is_ok());
    assert_eq!([c.exists(), d.exists()].iter().filter(|e| **e).count(), 1);

    assert_eq!(engine::link_copy(&a, &b), Vec::<String>::new());
    assert_eq!(a.metadata().unwrap().ino(), b.metadata().unwrap().ino());
    engine::log("trashed 1 ", Some(&b), "");
    let log = fs::read(engine::state().join("history.log")).unwrap();
    assert!(log.ends_with(b"/new?line?[31m\n"));
    assert_eq!(delete(&r), Vec::<String>::new());
    assert!(!there(&r));
}

/// The tree changes all the time while it is scanned, measured and hashed: no panic, no wrong duplicate.
#[test]
fn scanning_a_moving_tree() {
    let _g = start();
    let r = fresh("busy");
    let data = noise(1 << 20);
    for n in 0..20 {
        put(r.join(format!("still/{n}/f")), &vec![n as u8; 5000]);
    }
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        for k in 0..2u8 {
            let (r, data, stop) = (&r, &data, &stop);
            s.spawn(move || for n in (0..6).cycle() {
                if stop.load(Relaxed) {
                    break;
                }
                let d = r.join(format!("move{k}/{n}"));
                let _ = fs::create_dir_all(d.join("x/y"));
                let mut mine = data.clone();
                mine[500_000] = n; // same size and ends, different middle
                let _ = fs::write(d.join("x/f"), &mine);
                let _ = fs::write(d.join("x/y/f"), &mine);
                let _ = fs::rename(d.join("x/y"), d.join("z"));
                let _ = fs::remove_dir_all(r.join(format!("move{k}/{}", (n + 3) % 6)));
            });
        }
        for _ in 0..60 {
            let t = walk(&r);
            assert!(t.size(&r.join("still")).unwrap() >= 20 * 8192);
            assert!(t.dirs.iter().skip(1).all(|d| !d.name.is_empty()));
            measure(&[&r], None);
            for g in duplicates(&r) {
                let n = |p: &Path| p.strip_prefix(&r).unwrap().components().nth(1).unwrap().as_os_str().to_owned();
                assert!(g.files.iter().all(|f| n(&f.path) == n(&g.files[0].path)), "{g:?}");
            }
        }
        stop.store(true, Relaxed);
    });
}

#[test]
fn a_stopped_scan_gives_nothing() {
    let _g = start();
    let p = Progress::default();
    p.stop.store(true, Relaxed);
    assert!(scan(home(), &p).is_none());
    let r = fresh("stopped");
    let data = noise(1 << 20);
    put(r.join("a"), &data);
    put(r.join("b"), &data);
    let d = Duplicates::default();
    d.stop.store(true, Relaxed);
    d.run(Duplicates::candidates(&walk(&r)));
    assert!(d.groups.lock().unwrap().is_empty());
}

/// Between the scan and the hashing a file was changed, replaced by a symlink, or replaced by a pipe (which would hang).
#[test]
fn files_that_changed_before_hashing_are_left_out() {
    let _g = start();
    let r = fresh("swap");
    let data = noise(2 << 20);
    for f in ["a", "b", "c", "d", "e"] {
        put(r.join(f), &data);
    }
    let files = Duplicates::candidates(&walk(&r));
    assert_eq!(files.len(), 5);
    std::thread::sleep(Duration::from_millis(20));
    fs::write(r.join("c"), &data).unwrap(); // same bytes, but touched since
    fs::remove_file(r.join("d")).unwrap();
    symlink(r.join("a"), r.join("d")).unwrap();
    fs::remove_file(r.join("e")).unwrap();
    assert!(Command::new("mkfifo").arg(r.join("e")).status().unwrap().success());
    let d = Duplicates::default();
    d.run(files);
    let g = d.groups.into_inner().unwrap();
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].files.iter().map(|f| f.path.clone()).collect::<HashSet<_>>(), HashSet::from([r.join("a"), r.join("b")]));
}

/// Many groups finish on different threads: every set is complete, right, and in order of what it saves.
#[test]
fn duplicate_sets_are_complete_and_ordered() {
    let _g = start();
    let r = fresh("sets");
    for n in 0..12usize {
        let mut data = noise((1 << 20) + n * 300_000);
        for c in 0..2 + n % 3 {
            put(r.join(format!("{c}/{n}")), &data);
        }
        let mid = data.len() / 2;
        data[mid] ^= 1;
        put(r.join(format!("odd/{n}")), &data);
    }
    let g = duplicates(&r);
    assert_eq!(g.len(), 12);
    let saved: Vec<u64> = g.iter().map(|g| g.size * (g.files.len() as u64 - 1)).collect();
    // ordered by the size of the candidate set, which had one odd file more
    assert!(g.windows(2).all(|w| w[0].size * w[0].files.len() as u64 >= w[1].size * w[1].files.len() as u64), "{saved:?}");
    for s in &g {
        let first = fs::read(&s.files[0].path).unwrap();
        assert!(s.files.iter().all(|f| fs::read(&f.path).unwrap() == first));
        assert_eq!(s.files.len(), 2 + s.files[0].path.file_name().unwrap().to_str().unwrap().parse::<usize>().unwrap() % 3);
    }
    assert!(dups::threads() >= 1);
}

#[test]
fn link_copy_notices_a_change_after_comparing() {
    let _g = start();
    fresh("lc");
    let (a, b) = (put(h("lc/a"), b"same"), put(h("lc/b"), b"same"));
    std::thread::sleep(Duration::from_millis(20));
    let e = engine::link_copy_with(&a, &b, || fs::write(&b, b"new!").unwrap());
    assert!(e[0].contains("changed"), "{e:?}");
    assert_eq!(fs::read(&b).unwrap(), b"new!");
    fs::write(&b, b"same").unwrap();
    let e = engine::link_copy_with(&a, &b, || { fs::remove_file(&a).unwrap(); fs::write(&a, b"evil").unwrap() });
    assert!(e[0].contains("changed"), "{e:?}");
    assert_eq!(fs::read(&b).unwrap(), b"same");
    let e = engine::link_copy_with(&a, &b, || ());
    assert!(e[0].contains("identical"));
    symlink(&b, h("lc/s")).unwrap();
    assert!(engine::link_copy(&b, &h("lc/s"))[0].contains("not a regular file"));
    assert_eq!(ls(h("lc")), ["a", "b", "s"]);
}

#[test]
fn trash_is_undoable_and_guarded() {
    let _g = start();
    let p = make("bin me/file");
    assert_eq!(engine::trash(&h("bin me")), Vec::<String>::new());
    assert!(!there(&p));
    assert!(h(".local/share/Trash/files/bin me/file").exists());
    assert!(h(".local/share/Trash/info/bin me.trashinfo").exists());
    make("Documents/a");
    assert!(!engine::trash(&h("Documents")).is_empty() && h("Documents/a").exists());
    assert!(!engine::trash(&h("nothing here")).is_empty());
    let odd = put(h("odd").join(OsStr::from_bytes(b"\xffx")), b"x");
    assert_eq!(engine::trash(&odd), Vec::<String>::new());
    assert!(!there(odd));
}

#[test]
fn unreadable_folder_is_reported_not_forced() {
    use std::os::unix::fs::PermissionsExt;
    let _g = start();
    let p = make("locked/in/file");
    fs::set_permissions(h("locked/in"), fs::Permissions::from_mode(0o500)).unwrap();
    let e = delete(&h("locked"));
    assert!(e.len() == 1 && e[0].ends_with("Permission denied"), "{e:?}");
    assert!(p.exists());
    fs::set_permissions(h("locked/in"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(delete(&h("locked")).is_empty());
}

#[test]
fn folders_deeper_than_a_path_can_be() {
    let _g = start();
    let r = fresh("deep");
    let sh = "i=0; while [ $i -lt 120 ]; do mkdir -p $1 && cd -P $1 || exit 1; echo x > f; i=$((i+1)); done";
    assert!(Command::new("sh").args(["-c", sh, "sh", &"n".repeat(60)]).current_dir(&r).status().unwrap().success());
    walk(&r); // cannot see all of it, but must not fail
    assert_eq!(delete(&r), Vec::<String>::new());
    assert!(!there(&r));
}

#[test]
fn user_folders_mounts_and_paths() {
    let _g = start();
    put(h(".config/user-dirs.dirs"), b"# x\nXDG_MUSIC_DIR=\"$HOME/My Tunes/\"\nXDG_VIDEOS_DIR=\"/data/v\"\n");
    assert_eq!(engine::user_dirs(), [h("My Tunes"), PathBuf::from("/data/v")]);
    make("My Tunes/a");
    refused(h("My Tunes"));
    fs::remove_file(h(".config/user-dirs.dirs")).unwrap();
    assert_eq!(engine::parse_mounts(b"1 2 0:1 / /mnt/a\\040b\\134c rw - ext4 x rw\n2 2 0:1 / / rw\n"),
               [PathBuf::from("/mnt/a b\\c"), PathBuf::from("/")]);
    symlink("loop", h("loop")).unwrap();
    assert!(engine::realpath(&h("loop/x")).is_err() && guard(&h("loop/x")).is_err());
    symlink("Documents", h("alias")).unwrap();
    assert_eq!(engine::realpath(&h("alias/none/../x")).unwrap(), h("Documents/x"));
    for l in ["loop", "alias"] {
        fs::remove_file(h(l)).unwrap();
    }
    assert!(!inside(Path::new("/home/ab"), Path::new("/home/a")));
}

#[test]
fn forgetting_updates_the_totals() {
    let _g = start();
    let r = fresh("forget");
    put(r.join("a/b/big"), &[1; 2 << 20]);
    put(r.join("a/c"), &[1; 4096]);
    let mut t = walk(&r);
    let n = t.size(&r.join("a/b")).unwrap();
    let before = t.dirs[0].size;
    t.forget(&r.join("a/b"), n);
    assert_eq!(t.dirs[0].size, before - n);
    assert!(t.big.is_empty() && t.find(&r.join("a/b")).is_none());
}

#[test]
fn drawing_every_tab_at_every_size() {
    let _g = start();
    let r = fresh("draw");
    put(r.join("wide \u{6f22}\u{5b57}.mkv"), &[1; 2 << 20]);
    put(r.join(OsStr::from_bytes(b"x\x1b[2J\xff/f.mp3")), &[1; 3 << 20]);
    let mut app = App::idle(&r, true);
    app.tree = Some(walk(&r));
    for (w, h) in [(10, 3), (72, 14), (100, 30), (240, 70)] {
        for tab in 0..6 {
            app.tab = tab;
            for c in [Input::Down, Input::Enter, Input::Char(' '), Input::Up, Input::Click(5, 5), Input::Back, Input::End] {
                let rows = app.rows();
                let g = app.draw(w, h, &rows);
                assert!((0..h).all(|y| !g.row(y).contains(char::is_control)));
                app.key(c, &rows);
            }
        }
    }
    let rows = app.rows();
    let g = app.draw(100, 30, &rows);
    assert!((0..30).any(|y| g.row(y).contains("\u{6f22}\u{5b57}.mkv")));
}

#[test]
fn answers_and_texts() {
    assert!(tui::agrees("y", None) && !tui::agrees("", None) && !tui::agrees("DELETE", None));
    assert!(tui::agrees("RISKY", Some("RISKY")) && !tui::agrees("y", Some("RISKY")) && !tui::agrees("risky", Some("RISKY")));
    assert_eq!([0, 1023, 1024, 1536 << 10, 5 << 40].map(engine::human), ["0B", "1023B", "1K", "1.5M", "5.0T"]);
    let codes = catalog::language_codes("C\nC.utf8\nen_IN.utf8\nhi_IN\nPOSIX\n\nde:fr_FR:");
    assert_eq!(codes, BTreeSet::from(["de", "en", "fr", "hi"].map(String::from)));
    let (gone, new) = catalog::parse_simulation("Reading\nRemv a:amd64 [1]\nPurg b [2]\nInst c (3)\nConf c\n");
    assert_eq!((gone.len(), new.len()), (2, 1));
    assert_eq!(["a.ts", "x.so.1", "b", ".mp4", "C.MKV", "q.zzz"].map(|n| treemap::KINDS[treemap::kind(OsStr::new(n))]),
               ["code", "program", "other", "video", "video", "other"]);
    assert_eq!(sys::out(&["/no/such/program"]), "");
}

#[test]
fn command_line() {
    let p = |s: &str| cli::parse(s.split_whitespace().map(OsString::from));
    assert_eq!(p("").unwrap().mode, 3);
    let a = p("--dry --root=/x --mode 5 --rep").unwrap();
    assert!(a.dry_run && a.report && a.mode == 5 && a.root == Some("/x".into()));
    for bad in ["--mode 6", "--mode 0", "--mode x", "--mode", "--r", "extra", "--report=1", "-x", "--root --report"] {
        assert_eq!(p(bad).is_err(), true, "{bad}");
    }
}
