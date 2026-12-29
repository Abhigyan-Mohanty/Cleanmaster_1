"""Safety tests. Everything happens in a throwaway home folder: python3 test_cleanmaster.py"""
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest

TMP = tempfile.mkdtemp(prefix="cleanmaster-test-")
REAL_HOME = os.path.expanduser("~")
os.environ["HOME"] = os.path.join(TMP, "home")
os.environ.pop("XDG_DATA_HOME", None)
os.makedirs(os.environ["HOME"])
sys.dont_write_bytecode = True
import catalog
import engine
import tui
import treemap

H = engine.HOME


def make(rel, data=b"x", base=H):
    p = os.path.join(base, rel)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "wb") as f:
        f.write(data)
    return p


def found():
    items = []
    for src in (catalog.browsers, catalog.apps, catalog.graphics, catalog.developer):
        items += src()
    return {i.name: i for i in items}


class Guard(unittest.TestCase):
    def refused(self, path):
        with self.assertRaises(engine.Refused):
            engine.guard(path)
        self.assertTrue(engine.delete(path))
        self.assertTrue(os.path.lexists(path))

    def test_protected_places(self):
        make("Documents/a"); make(".ssh/id"); make(".config/x/y"); make(".local/share/keyrings/k")
        for p in ("", "Documents", ".ssh", ".ssh/id", ".config", ".local", ".local/share", ".local/share/keyrings/k"):
            self.refused(os.path.join(H, p))
        for p in ("/", "/usr/bin/env", "/tmp", "/home", "/etc/passwd", REAL_HOME, H + "/../"):
            self.refused(p)

    def test_symlink_is_removed_but_not_followed(self):
        victim = make("victim/keep", base=TMP)
        make("d/file")
        os.symlink(os.path.dirname(victim), os.path.join(H, "d/link"))
        self.assertEqual(engine.delete(os.path.join(H, "d")), [])
        self.assertTrue(os.path.exists(victim))

    def test_path_through_symlink_out_of_home(self):
        os.symlink("/usr", os.path.join(H, "sneaky"))
        self.refused(os.path.join(H, "sneaky/bin"))

    def test_symlinked_cache_folder_is_ignored(self):
        make("elsewhere/precious")
        os.makedirs(os.path.join(H, ".cache"), exist_ok=True)
        os.symlink(os.path.join(H, "elsewhere"), os.path.join(H, ".cache/pip"))
        self.assertEqual(found()["pip cache"].paths, [])
        os.unlink(os.path.join(H, ".cache/pip"))


class Measure(unittest.TestCase):
    def test_shared_hardlinks_free_nothing(self):
        a = make("m/a", b"x" * 100000)
        os.makedirs(H + "/other", exist_ok=True)
        os.link(a, H + "/other/b")
        self.assertLess(engine.measure([H + "/m"]), 50000)
        self.assertGreater(engine.measure([H + "/m", H + "/other"]), 90000)

    def test_stale(self):
        p = make("old", b"")
        os.utime(p, (1, 1))
        self.assertFalse(engine.stale(p, 3))      # old mtime but created just now
        self.assertTrue(engine.stale(p, -1))
        self.assertFalse(engine.stale(p, -1, {p}))   # open somewhere


class Catalog(unittest.TestCase):
    def test_browser_keeps_logins(self):
        base = ".config/BraveSoftware/Brave-Browser/Default/"
        for f in ("Login Data", "Cookies", "History", "Bookmarks", "Cache/d", "Code Cache/d"):
            make(base + f)
        item = found()["Brave cache"]
        for p in item.paths:
            self.assertEqual(engine.delete(p), [])
        self.assertEqual(sorted(os.listdir(os.path.join(H, base))), ["Bookmarks", "Cookies", "History", "Login Data"])

    def test_open_profile_is_busy(self):
        p = make(".config/BraveSoftware/Brave-Browser/Default/Cookies")
        with open(p):
            self.assertTrue(catalog.still_busy(found()["Brave cache"]))
        self.assertFalse(catalog.still_busy(found()["Brave cache"]))

    def test_unknown_cache_needs_review(self):
        make(".cache/some_env/pyvenv.cfg"); make(".cache/whatever/f"); make(".cache/fontconfig/f")
        f = found()
        self.assertEqual([f["~/.cache/" + n].level for n in ("some_env", "whatever", "fontconfig")], [2, 2, 1])

    def test_kernels(self):
        pk = lambda *vs: [f"linux-image-{v}-generic" for v in vs] + [f"linux-modules-{v}-generic" for v in vs] + \
            ["linux-generic-hwe-24.04", "linux-firmware"]
        three = pk("6.14.0-37", "7.0.0-9", "7.0.0-44")
        self.assertEqual(catalog.old_kernels(three, "7.0.0-44-generic"),
                         (["6.14.0-37"], ["linux-image-6.14.0-37-generic", "linux-modules-6.14.0-37-generic"]))
        self.assertEqual(catalog.old_kernels(three, "6.14.0-37-generic"), ([], []))
        self.assertEqual(catalog.old_kernels(three, "6.99.0-custom"), ([], []))
        self.assertEqual(catalog.old_kernels(pk("7.0.0-4", "7.0.0-43", "7.0.0-44"), "7.0.0-44-generic")[1],
                         ["linux-image-7.0.0-4-generic", "linux-modules-7.0.0-4-generic"])

    def test_claude_versions(self):
        for n in range(4):
            os.utime(make(f".local/share/claude/versions/{n}"), (n + 1, n + 1))
        os.makedirs(H + "/.local/bin", exist_ok=True)
        os.symlink(H + "/.local/share/claude/versions/0", H + "/.local/bin/claude")
        self.assertEqual([os.path.basename(p) for p in found()["Old Claude Code versions"].paths], ["1"])

    def test_log_pattern(self):
        for f, yes in (("syslog.1", 1), ("a.log.2.gz", 1), ("Xorg.0.log.old", 1), ("syslog", 0), ("Xorg.0.log", 0)):
            self.assertEqual(bool(catalog.ROTATED.match("/var/log/" + f)), bool(yes), f)

    def test_find_command_matches_only_rotated(self):
        d = os.path.join(TMP, "log")
        for f in ("syslog", "syslog.1", "a.gz", "Xorg.0.log", "journal/x.gz"):
            make(f, base=d)
        cmd = next(i for i in catalog.system() if i.name == "Rotated logs").cmds[0]
        self.assertEqual(cmd[:2], ["sudo", "find"])
        subprocess.run([c.replace("/var/log", d) for c in cmd[1:]], check=True)
        self.assertEqual(sorted(os.listdir(d)), ["Xorg.0.log", "journal", "syslog"])
        self.assertEqual(os.listdir(d + "/journal"), ["x.gz"])


class TreeViews(unittest.TestCase):
    def setUp(self):
        self.r = os.path.join(H, "tree")
        shutil.rmtree(self.r, ignore_errors=True)

    def scan(self):
        t = engine.Tree(self.r)
        t.run()
        return t

    def test_artifacts_need_proof(self):
        make("tree/js/package.json"); make("tree/js/node_modules/a/node_modules/b")
        make("tree/notes/node_modules/mine"); make("tree/photos/build/pic"); make("tree/photos/target/pic")
        make("tree/c/build/CMakeCache.txt"); make("tree/py/.venv/pyvenv.cfg"); make("tree/.app/venv/pyvenv.cfg")
        self.assertEqual({os.path.relpath(p, self.r) for p, _ in self.scan().artifacts},
                         {"js/node_modules", "c/build", "py/.venv"})

    def test_total_matches_du(self):
        for n in range(30):
            make(f"tree/{n % 4}/{n % 3}/{n}", b"z" * n * 5000)
        du = int(subprocess.run(["du", "-s", "-B1", self.r], capture_output=True, text=True).stdout.split()[0])
        self.assertEqual(self.scan().size[self.r] + os.lstat(self.r).st_blocks * 512, du)

    def test_duplicates(self):
        a = os.urandom(3 << 20)
        make("tree/a", a); make("tree/b", a); make("tree/.hidden/c", a)
        make("tree/almost", a[:1 << 20] + b"!" + a[(1 << 20) + 1:])   # same size, same ends
        os.link(self.r + "/a", self.r + "/hard")
        d = engine.Duplicates(self.scan())
        d.run()
        self.assertEqual(len(d.groups), 1)
        names = {os.path.basename(f[0]) for f in d.groups[0][1]}
        self.assertEqual(len(names), 2)
        self.assertIn("b", names)

        app = tui.App.__new__(tui.App)
        app.tab, app.dups, app.msg = 3, d, ""
        app.sel = [set() for _ in range(5)]
        x, y = [f[0] for f in d.groups[0][1]]
        app.toggle(x); app.toggle(y)
        self.assertEqual(app.sel[3], {x})         # the last copy cannot be picked
        self.assertIsNone(app.check_dup(x))
        with open(y, "ab") as f:
            f.write(b"changed")
        self.assertIn("changed", app.check_dup(x))


class Modes(unittest.TestCase):
    def test_added_game_prefixes_are_never_orphans(self):
        s = ".local/share/Steam/steamapps/"
        make(s + "appmanifest_10.acf")
        for n in (10, 20, 2442521149):
            make(f"{s}compatdata/{n}/save")
        item = found()["Proton data of removed games"]
        self.assertEqual([os.path.basename(p) for p in item.paths], ["20"])
        self.assertEqual(item.level, catalog.RISKY)

    def test_mode_hides_and_shortcuts_stay_low(self):
        app = tui.App.__new__(tui.App)
        app.tab, app.show_small, app.items = 0, False, [
            catalog.Item("System", str(n), n, "", ["x"], size=5 << 20) for n in range(5)]
        app.sel, app.pos = [set() for _ in range(6)], [0] * 6
        for app.mode in range(1, 6):
            self.assertEqual([i.level for i in app.visible()], list(range(app.mode)))
            app.key(ord("m"), app.rows_clean(), None)
            self.assertLessEqual({k[1] for k in app.sel[0]}, {"0", "1"})
        app.sel[0] = {("System", "4")}
        app.key(ord("-"), app.rows_clean(), None)
        self.assertEqual(app.sel[0], set())

    def test_translation_command_keeps_my_languages(self):
        d = os.path.join(TMP, "share")
        for n in ("en", "en_GB", "en@quot", "de", "pt_BR", "eno"):
            make(f"locale/{n}/f", base=d)
        make("locale/locale.alias", base=d); make("help/C/f", base=d); make("help/fr/f", base=d)
        cmd = next(i for i in catalog.filesystem() if i.name.startswith("Translations")).cmds[0]
        subprocess.run([c.replace("/usr/share", d) for c in cmd[1:]], check=True)
        self.assertEqual(sorted(os.listdir(d + "/locale")), ["en", "en@quot", "en_GB", "locale.alias"])
        self.assertEqual(os.listdir(d + "/help"), ["C"])

    def test_vacuum_keeps_rows(self):
        import sqlite3
        p = os.path.join(H, "t.db")
        con = sqlite3.connect(p)
        con.execute("create table t(x)")
        con.executemany("insert into t values(?)", [("y" * 1000,)] * 3000)
        con.execute("delete from t where rowid > 10")
        con.commit(); con.close()
        self.assertGreater(catalog.unused_pages(p), 1 << 20)
        before = os.path.getsize(p)
        self.assertEqual(catalog.vacuum(p), [])
        self.assertLess(os.path.getsize(p), before / 10)
        self.assertEqual(sqlite3.connect(p).execute("select count(*) from t").fetchone(), (10,))

    def test_link_copy(self):
        a, b, c = make("l/a", b"same"), make("l/b", b"same"), make("l/c", b"diff")
        self.assertEqual(engine.link_copy(a, b), [])
        self.assertTrue(os.path.samefile(a, b))
        self.assertTrue(engine.link_copy(a, c))
        self.assertEqual(open(c).read(), "diff")
        self.assertEqual(sorted(os.listdir(H + "/l")), ["a", "b", "c"])


class TreeMap(unittest.TestCase):
    def test_squarify_areas(self):
        sizes = [50, 30, 10, 5, 3, 1, 1]
        rects = treemap.squarify(sizes, 0, 0, 80, 40)
        for s, (x, y, w, h) in zip(sizes, rects):
            self.assertAlmostEqual(w * h, s * 32, places=4)
            self.assertTrue(x >= -1e-6 and y >= -1e-6 and x + w <= 80.001 and y + h <= 40.001)

    def test_tiles_do_not_overlap_and_can_be_walked(self):
        for n in range(9):
            make(f"map/d{n}/f.mp4", b"z" * (n + 1) * 400000)
        t = engine.Tree(H + "/map")
        t.run()
        tiles = treemap.Map(t).layout(t.root, 0, 3, 100, 30)
        tops, cells = [x for x in tiles if x.depth == 0], set()
        for x in tops:
            mine = {(i, j) for i in range(x.x, x.x + x.w) for j in range(x.y, x.y + x.h)}
            self.assertFalse(mine & cells)
            cells |= mine
        self.assertEqual(len(cells), 3000)
        seen, todo = set(), [tops[0].path]
        while todo:
            p = todo.pop()
            if p not in seen:
                seen.add(p)
                todo += [treemap.neighbour(tiles, p, *d) for d in ((1, 0), (-1, 0), (0, 1), (0, -1))]
        self.assertEqual(seen, {x.path for x in tops if x.path})


class Run(unittest.TestCase):
    def test_dry_run_changes_nothing(self):
        p = make(".cache/pip/x")
        i = catalog.Item("g", "n", 0, "", [p], [["touch", H + "/ran"]], 1)
        tui.run_items([i], H, dry=True)
        self.assertTrue(os.path.exists(p))
        self.assertFalse(os.path.exists(H + "/ran"))
        tui.run_items([i], H)
        self.assertFalse(os.path.exists(p))
        self.assertTrue(os.path.exists(H + "/ran"))


if __name__ == "__main__":
    try:
        unittest.main(buffer=True)
    finally:
        shutil.rmtree(TMP, ignore_errors=True)
