"""Curses front end. Deletions run on the plain terminal so sudo and apt can ask their own questions."""
import curses
import os
import shutil
import subprocess
import threading
import time

import catalog
import engine
import treemap
from catalog import COST, EXTREME, LEVELS, MODES, REVIEW, RISKY, SAFE
from engine import HOME, MiB, human

TABS = ("Clean", "Explore", "Big files", "Duplicates", "Dev junk", "Map")
KEYS = ("+/- mode  space pick  s safe  m safe+costs  n none  h small  r rescan  ENTER clean",
        "ENTER open  left back  g home/disk  space pick  n none  t move to Trash",
        "space pick  n none  o sort by size/age  t move to Trash",
        "space pick  a all but oldest  n none  t move to Trash  l link (mode 4)",
        "space pick  a all idle 30+ days  n none  ENTER delete",
        "arrows/click move  ENTER zoom in  b back  g home/disk  space pick  t Trash")
HIDE_BELOW = MiB


# background colours of the map: (256-colour, 8-colour), in the order of treemap.KINDS
MAP_COLOURS = ((240, 4), (167, 1), (72, 2), (179, 3), (133, 5), (74, 6), (109, 4), (187, 7), (246, 7))
MAP_PAIR, PICKED = 20, 40


def short(path):
    return "~" + path[len(HOME):] if engine.inside(path, HOME) else path


def clean_text(s):
    return "".join(c if c.isprintable() else "?" for c in s.encode("utf-8", "replace").decode())


class App:
    def __init__(self, root, dry):
        self.root, self.dry = root, dry
        self.home, self.mode = root, 3
        self.sizes, self.map, self.tiles, self.peek = {}, None, (None, []), ""
        self.tab, self.msg, self.quit = 0, "", False
        self.pos, self.top = [0] * 6, [0] * 6
        self.sel = [set() for _ in range(6)]
        self.show_small, self.by_age = False, False
        self.cwd = root
        self.rescan()

    # ---------------------------------------------------------------- scanning
    def rescan(self, tree=True):
        self.items, self.scanning = [], True
        if tree:
            self.rescan_tree()
        self.sel[0].clear()
        batch = self.items

        def job():
            try:
                catalog.scan(batch.append)
            except Exception as e:   # keep the interface alive and say so
                self.msg = f"Scan problem: {e!r}"
            if batch is self.items:
                self.scanning = False
        threading.Thread(target=job, daemon=True).start()

    def rescan_tree(self):
        if hasattr(self, "tree"):
            self.tree.stop.set()
        self.tree, self.dups = engine.Tree(self.root), None
        self.cwd = self.root
        for s in self.sel[1:]:
            s.clear()
        threading.Thread(target=self.tree.run, daemon=True).start()

    def start_dups(self):
        """Reading every candidate is heavy on disk, so it only starts when the tab is opened."""
        if self.tab == 3 and self.dups is None and self.tree.done:
            self.dups = engine.Duplicates(self.tree)
            threading.Thread(target=self.dups.run, daemon=True).start()

    # ---------------------------------------------------------------- rows: (key or None, text, colour, size, detail)
    def rows(self):
        return (self.rows_clean, self.rows_explore, self.rows_big, self.rows_dups, self.rows_dev, self.rows_map)[self.tab]()

    def visible(self):
        return [i for i in list(self.items) if i.level < self.mode
                and (self.show_small or i.size is None or i.size >= HIDE_BELOW)]

    def rows_clean(self):
        rows, items = [], self.visible()
        for group in ("Yours", "System", "Browsers", "App caches", "Graphics", "Developer"):
            mine = sorted((i for i in items if i.group == group), key=lambda i: -(i.size or 0))
            if mine:
                rows.append((None, f"{group}  {human(sum(i.size or 0 for i in mine))}", 4, None, ""))
            for i in mine:
                tag = "in use" if i.busy else LEVELS[i.level]
                lock = " (password)" if i.root else ""
                where = " && ".join(" ".join(c) for c in i.cmds) or ", ".join(short(p) for p in (i.paths or i.compact)[:6])
                rows.append((i.key, f"{tag:<7} {i.name}{lock}", 5 if i.busy else (1, 2, 3, 7, 8)[i.level], i.size,
                             f"{i.note}\n{where}"))
        return rows

    def rows_explore(self):
        if not self.tree.done:
            return []
        out = [(p, os.path.basename(p) + "/", 0, self.tree.size.get(p, 0)) for p in self.tree.kids.get(self.cwd, ())]
        try:
            with os.scandir(self.cwd) as it:
                out += [(e.path, e.name, 6, e.stat(follow_symlinks=False).st_blocks * 512) for e in it
                        if not e.is_dir(follow_symlinks=False)]
        except OSError:
            pass
        out.sort(key=lambda r: -r[3])
        most = max([r[3] for r in out] or [1]) or 1
        return [(p, f"{'#' * round(12 * s / most):<12} {n}", c, s, short(p)) for p, n, c, s in out]

    def rows_map(self):
        if not self.tree.done:
            return []
        stamp = (id(self.tree), len(self.tree.big), self.tree.size.get(self.root))
        if self.map is None or self.map[0] != stamp:
            self.map = (stamp, treemap.Map(self.tree))
        return [(p, os.path.basename(p), 0, s, short(p)) for p, s, _ in self.map[1].children(self.cwd)[0][:treemap.MOST]
                if s]

    def draw_map(self, scr, rows, put, H, W):
        """Nested boxes in lines 3 to H-6; the area of a box is its share of the space."""
        want = (self.map[0], self.cwd, H, W)
        if self.tiles[0] != want:
            self.tiles = (want, self.map[1].layout(self.cwd, 0, 3, W - 1, H - 8))
        chosen = rows[self.pos[5]][0] if rows else None
        for t in self.tiles[1]:
            here = t.owner and t.owner == chosen and t.depth == 0
            picked = t.owner in self.sel[5]
            attr = curses.color_pair(PICKED if picked else MAP_PAIR + treemap.KINDS.index(t.kind))
            for y in range(t.y, t.y + t.h):
                put(y, t.x, ("\u258f" if t.w > 1 else " ") + " " * (t.w - 1), attr)
            label = f"{t.name} {human(t.size)}"
            label = label if len(label) < t.w else t.name[:t.w - 1]
            put(t.y, t.x + 1, label, attr | curses.A_BOLD if t.depth == 0 else attr)
            if here:
                put(t.y, t.x, f" {'x' if picked else '>'} {label}"[:t.w].ljust(t.w), curses.A_REVERSE | curses.A_BOLD)
        for t in self.tiles[1]:   # frame the chosen box last, so its contents do not cover it
            if t.depth == 0 and t.path and t.path == chosen:
                for y in range(t.y, t.y + t.h):
                    put(y, t.x, " ", curses.A_REVERSE)
                    put(y, t.x + t.w - 1, " ", curses.A_REVERSE)
                if t.h > 1:
                    put(t.y + t.h - 1, t.x, " " * t.w, curses.A_REVERSE)
        x = 1
        for n, k in enumerate(treemap.KINDS):
            put(H - 5, x, f" {k} ", curses.color_pair(MAP_PAIR + n))
            x += len(k) + 3
        if rows:
            total = self.tree.size.get(self.cwd) or 1
            _, _, _, size, path = rows[self.pos[5]]
            put(H - 4, 1, f"{path}  {human(size)}, {size / total:.1%} of {short(self.cwd)}")
            put(H - 3, 1, self.peek)

    def rows_big(self):
        if not self.tree.done:
            return []
        files = self.tree.big[:500]
        if self.by_age:
            files = sorted(files, key=lambda f: f[2])
        return [(p, f"{(time.time() - m) / 86400:>5.0f}d  {short(p)}", 0, s, p) for s, p, m, *_ in files]

    def rows_dups(self):
        rows = []
        for n, (size, files) in enumerate(list(self.dups.groups) if self.dups else [], 1):
            rows.append((None, f"Set {n}: {len(files)} identical files, {human(size)} each", 4, None, ""))
            rows += [(f[0], short(f[0]), 0, size, f"Changed {time.strftime('%F', time.localtime(f[1]))}. At least one "
                      f"copy in every set is always kept.\n{f[0]}") for f in files]
        return rows

    def dev_items(self):
        """[(label, paths, idle days, note)]; bytecode folders are lumped together."""
        if not self.tree.done:
            return []
        out, tiny = [], []
        for path, newest in self.tree.artifacts:
            name = os.path.basename(path)
            if name in engine.ALWAYS_JUNK:
                tiny.append(path)
                continue
            idle = (time.time() - newest) / 86400 if newest else 0
            env = name in ("venv", ".venv", "env")
            out.append((path, [path], idle, "A virtualenv. Reinstall its packages to use the project again; anything you "
                        "installed by hand and did not write down is lost." if env else
                        "Generated. The project's install or build command makes it again."))
        if tiny:
            out.append(("python-caches", tiny, 999, "Bytecode, test and linter caches. Python makes them again by itself."))
        return out

    def rows_dev(self):
        rows = []
        for label, paths, idle, note in self.dev_items():
            text = short(label) if len(paths) == 1 and label == paths[0] else f"Python caches in {len(paths)} folders"
            days = "" if idle == 999 else f"idle {idle:.0f}d"
            rows.append((label, f"{days:<10} {text}", 0, sum(self.tree.size.get(p, 0) for p in paths), note))
        return sorted(rows, key=lambda r: -r[3])

    def status(self):
        if self.tab == 0:
            text = f"Mode {self.mode} of 5: {MODES[self.mode - 1]}."
            if self.scanning:
                return text + " scanning..."
            above = [i for i in self.items if i.level >= self.mode]
            hidden = len(self.items) - len(self.visible()) - len(above)
            if above:
                text += f" Higher modes: {len(above)} more, {human(sum(i.size or 0 for i in above))} (press +)."
            return text + (f" {hidden} under 1 MB hidden." if hidden else "")
        if not self.tree.done:
            return f"scanning {short(self.root)}: {self.tree.files:,} files..."
        if self.tab in (1, 5):
            return f"{short(self.cwd)}  {human(self.tree.size.get(self.cwd))}"
        if self.tab == 3 and self.dups:
            saved = human(sum(s * (len(g) - 1) for s, g in list(self.dups.groups)))
            return f"{saved} in extra copies" + ("" if self.dups.done else f"  ({self.dups.stage})")
        return ""

    # ---------------------------------------------------------------- drawing
    def draw(self, scr, rows):
        H, W = scr.getmaxyx()
        scr.erase()

        def put(y, x, text, attr=0):
            if 0 <= y < H and x < W - 1:
                try:
                    scr.addnstr(y, x, clean_text(text), W - 1 - x, attr)
                except curses.error:
                    pass
        if H < 14 or W < 72:
            put(0, 0, "Please make the window larger (72x14).")
            return scr.refresh()
        put(0, 0, " " * W, curses.A_REVERSE)
        put(0, 1, "Cleanmaster_1" + ("  DRY RUN" if self.dry else ""), curses.A_REVERSE | curses.A_BOLD)
        du = shutil.disk_usage(self.root)
        frac = du.used / du.total
        info = f"{human(du.free)} free of {human(du.total)} [{'#' * round(20 * frac):<20}] {frac:.0%} "
        put(0, max(26, W - 1 - len(info)), info, curses.A_REVERSE)
        x = 1
        for n, t in enumerate(TABS):
            put(1, x, f" {n + 1} {t} ", curses.A_REVERSE if n == self.tab else 0)
            x += len(t) + 5
        put(2, 1, self.status(), curses.color_pair(6))

        view = H - 8
        pos = self.pos[self.tab] = max(0, min(self.pos[self.tab], len(rows) - 1))
        if rows and rows[pos][0] is None:
            pos = self.pos[self.tab] = min(pos + 1, len(rows) - 1)
        if self.tab == 5 and self.map and self.tree.done:
            self.draw_map(scr, rows, put, H, W)
            return self.footer(scr, rows, put, H, W)
        top = self.top[self.tab]
        top = min(top, max(0, pos - 1)) if pos <= top else max(top, pos - view + 1)
        self.top[self.tab] = top = max(0, min(top, max(0, len(rows) - view)))
        for y, (key, text, colour, size, _) in enumerate(rows[top:top + view], 3):
            here = top + y - 3 == pos
            attr = curses.color_pair(3) | curses.A_BOLD | (curses.A_UNDERLINE if colour == 8 else 0) if colour > 6 \
                else curses.color_pair(colour)
            if key is None:
                put(y, 1, text, attr | curses.A_BOLD)
                continue
            attr |= curses.A_REVERSE if here else 0
            mark = "[x]" if key in self.sel[self.tab] else "[ ]"
            put(y, 1, f"{mark} {human(size):>7}  {text}".ljust(W - 2), attr)
        if not rows and not self.status().startswith(("scan", "wait")):
            put(4, 2, "Nothing here.")
        put(H - 5, 0, "-" * W, curses.color_pair(6))
        if rows:
            detail = rows[pos][4].split("\n")
            wrapped = [l[i:i + W - 3] for l in detail for i in range(0, max(1, len(l)), W - 3)]
            for n, line in enumerate(wrapped[:3]):
                put(H - 4 + n, 1, line)
        self.footer(scr, rows, put, H, W)

    def footer(self, scr, rows, put, H, W):
        self.sizes.update((r[0], r[3] or 0) for r in rows if r[0] is not None)
        picked = f"{len(self.sel[self.tab])} picked, {human(sum(self.sizes.get(k, 0) for k in self.sel[self.tab]))}   "
        put(H - 1, 0, " " * W, curses.A_REVERSE)
        put(H - 1, 1, self.msg or picked + "q quit  " + KEYS[self.tab], curses.A_REVERSE)
        scr.refresh()

    # ---------------------------------------------------------------- picking
    def toggle(self, key):
        sel = self.sel[self.tab]
        if key in sel:
            return sel.discard(key)
        if self.tab == 0:
            item = next(i for i in self.items if i.key == key)
            if item.busy:
                self.msg = f"{item.name} is in use. Close the program, then press r."
                return
        if self.tab == 3:
            files = next(g for _, g in self.dups.groups if any(f[0] == key for f in g))
            if all(f[0] in sel or f[0] == key for f in files):
                self.msg = "One copy has to stay."
                return
        sel.add(key)

    def key(self, c, rows, scr):
        self.msg, t = "", self.tab
        if t == 5 and self.map_key(c, rows):
            return
        cur = rows[self.pos[t]] if rows else None
        step = {curses.KEY_DOWN: 1, ord("j"): 1, curses.KEY_UP: -1, ord("k"): -1,
                curses.KEY_NPAGE: 15, curses.KEY_PPAGE: -15}.get(c)
        if step:
            p = max(0, min(self.pos[t] + step, len(rows) - 1))
            if rows and rows[p][0] is None:   # skip over headings
                p = p + 1 if step > 0 or p == 0 else p - 1
            self.pos[t] = p
        elif c == curses.KEY_HOME:
            self.pos[t] = 0
        elif c == curses.KEY_END:
            self.pos[t] = len(rows) - 1
        elif c == ord("q"):
            self.quit = True
        elif ord("1") <= c <= ord("6"):
            self.tab = c - ord("1")
        elif c == ord("\t"):
            self.tab = (t + 1) % 6
        elif c == ord("n"):
            self.sel[t].clear()
        elif c == ord("r"):
            self.rescan()
        elif c == ord(" ") and cur and cur[0] is not None:
            self.toggle(cur[0])
            self.pos[t] = min(self.pos[t] + 1, len(rows) - 1)
        elif t == 0 and c in (ord("s"), ord("m")):
            limit = SAFE if c == ord("s") else COST
            self.sel[0] = {i.key for i in self.visible() if i.level <= limit and not i.busy}
        elif t == 0 and c == ord("h"):
            self.show_small = not self.show_small
            self.sel[0] &= {i.key for i in self.visible()}
        elif t == 0 and c in (ord("+"), ord("="), ord("-")):
            self.mode = max(1, min(5, self.mode + (-1 if c == ord("-") else 1)))
            self.sel[0] &= {i.key for i in self.visible()}   # never keep a pick that is out of sight
            if self.mode > 3:
                self.msg = f"{MODES[self.mode - 1]} mode: read the note of each item. Shortcuts still pick only safe/costs."
        elif t in (1, 5) and c == ord("g"):
            self.root = "/" if self.root != "/" else self.home if self.home != "/" else HOME
            self.rescan_tree()
        elif t == 3 and c == ord("l") and self.sel[3]:
            if self.mode < 4:
                self.msg = "Linking copies needs mode 4 (Clean tab, press +)."
            else:
                self.outside(scr, self.do_link)
        elif t == 1 and c in (curses.KEY_RIGHT, ord("l"), 10, 13) and cur and cur[0] in self.tree.size:
            self.cwd, self.pos[1] = cur[0], 0
        elif t == 1 and c in (curses.KEY_LEFT, curses.KEY_BACKSPACE, 127) and self.cwd != self.root:
            came, self.cwd = self.cwd, os.path.dirname(self.cwd)
            self.pos[1] = next((n for n, r in enumerate(self.rows_explore()) if r[0] == came), 0)
        elif t == 2 and c == ord("o"):
            self.by_age = not self.by_age
        elif t == 3 and c == ord("a") and self.dups:
            self.sel[3] = {f[0] for _, g in self.dups.groups for f in g[1:]}
        elif t == 4 and c == ord("a"):
            self.sel[4] = {label for label, _, idle, _ in self.dev_items() if idle >= 30}
        elif t in (1, 2, 3, 5) and c == ord("t") and self.sel[t]:
            self.outside(scr, self.do_trash)
        elif t == 0 and c in (10, 13) and self.sel[0]:
            self.outside(scr, self.do_clean)
        elif t == 4 and c in (10, 13) and self.sel[4]:
            self.outside(scr, self.do_dev)

    def map_key(self, c, rows):
        """Keys that mean something different on the map. True if handled."""
        tiles = self.tiles[1]
        at = {r[0]: n for n, r in enumerate(rows)}
        cur = rows[self.pos[5]][0] if rows else None
        move = {curses.KEY_LEFT: (-1, 0), curses.KEY_RIGHT: (1, 0), curses.KEY_UP: (0, -1), curses.KEY_DOWN: (0, 1)}.get(c)
        if move:
            self.pos[5] = at.get(treemap.neighbour(tiles, cur, *move), self.pos[5])
        elif c == curses.KEY_MOUSE:
            try:
                _, x, y, _, _ = curses.getmouse()
            except curses.error:
                return True
            hit = [t for t in tiles if t.x <= x < t.x + t.w and t.y <= y < t.y + t.h]
            if hit and hit[0].owner in at:
                self.peek = f"Clicked: {short(hit[-1].path) if hit[-1].path else hit[-1].name}  {human(hit[-1].size)}"
                if hit[0].owner == cur:
                    self.zoom(cur)
                else:
                    self.pos[5] = at[hit[0].owner]
        elif c in (10, 13):
            self.zoom(cur)
        elif c in (ord("b"), curses.KEY_BACKSPACE, 127):
            if self.cwd != self.root:
                came, self.cwd, self.peek = self.cwd, os.path.dirname(self.cwd), ""
                self.pos[5] = next((n for n, r in enumerate(self.rows_map()) if r[0] == came), 0)
        elif c == ord(" ") and cur:
            self.toggle(cur)
        else:
            return False
        return True

    def zoom(self, path):
        if path in self.tree.size:
            self.cwd, self.pos[5], self.peek = path, 0, ""

    # ---------------------------------------------------------------- acting, on the plain terminal
    def outside(self, scr, action):
        curses.def_prog_mode()
        curses.endwin()
        print("\033[2J\033[H", end="")
        try:
            action()
        except KeyboardInterrupt:
            print("\nStopped. What was already removed stays removed.")
        try:
            input("\nPress Enter to go back. ")
        except (EOFError, KeyboardInterrupt):
            pass
        curses.reset_prog_mode()
        scr.clear()

    def confirm(self, danger):
        word = danger if isinstance(danger, str) else "DELETE"
        ask = f"Type {word} to go ahead: " if danger else "Go ahead? [y/N] "
        try:
            return input("\n" + ask).strip() in ({word} if danger else {"y", "Y", "yes"})
        except EOFError:
            return False

    def do_clean(self):
        items = sorted((i for i in self.items if i.key in self.sel[0]), key=lambda i: i.level)
        print(f"About to clean, about {human(sum(i.size or 0 for i in items))}:\n")
        for i in items:
            print(f"  {human(i.size):>7}  {LEVELS[i.level]:<7} {i.name}")
            if i.level >= REVIEW:
                print(clean_text(f"           ! {i.note}"))
        if any(i.paths for i in items):
            print("\nFiles are deleted for good, not moved to the Trash.")
        worst = max(i.level for i in items)
        if worst == EXTREME:
            print("\nEXTREME items change the system itself. Make a Timeshift snapshot first.")
        if not self.confirm({REVIEW: "DELETE", RISKY: "RISKY", EXTREME: "EXTREME"}.get(worst, False)):
            return print("Nothing was changed.")
        run_items(items, self.root, self.dry)
        if not self.dry:
            self.rescan(tree=False)
        self.sel[0].clear()

    def do_trash(self):
        t, paths = self.tab, sorted(self.sel[self.tab])
        paths = [p for p in paths if not any(engine.inside(p, q) for q in paths)]
        sizes = dict((r[0], r[3]) for r in self.rows() if r[0])
        size = lambda p: self.tree.size.get(p) or sizes.get(p) or engine.measure([p])
        print(f"Move {len(paths)} item(s), {human(sum(map(size, paths)))}, to the Trash:\n")
        for p in paths[:40]:
            print("  " + clean_text(short(p)))
        if len(paths) > 40:
            print(f"  ... and {len(paths) - 40} more")
        print("\nYou can restore them from the Trash. Space is freed when you empty it (Clean tab).")
        if not self.confirm(False):
            return print("Nothing was changed.")
        done = 0
        for p in paths:
            n = size(p)
            err = self.check_dup(p) if t == 3 else None
            if self.dry:
                print("would move " + clean_text(short(p)) + (f"  ({err})" if err else ""))
                continue
            errors = [err] if err else engine.trash(p)
            for e in errors:
                print("  skipped: " + clean_text(e))
            if not errors:
                done += 1
                engine.log(f"trashed {n} {p}")
                self.tree.forget(p, n)
                if self.dups:
                    self.drop_dup(p)
        if not self.dry:
            print(f"Moved {done} of {len(paths)}.")
            self.rescan(tree=False)
        for s in self.sel[1:]:
            s.clear()

    def do_link(self):
        paths = sorted(self.sel[3])
        print(f"Store {len(paths)} copies, {human(sum(self.sizes.get(p, 0) for p in paths))}, only once (hard links).\n")
        for p in paths[:40]:
            print("  " + clean_text(short(p)))
        if len(paths) > 40:
            print(f"  ... and {len(paths) - 40} more")
        print("\nEvery name stays where it is, but they become ONE file: editing one changes all of them, and they are\n"
              "no longer a backup of each other. Good for music and films, bad for documents and project data.")
        if not self.confirm("RISKY"):
            return print("Nothing was changed.")
        done = 0
        for p in paths:
            group = next((g for _, g in self.dups.groups if any(f[0] == p for f in g)), [])
            keep = next((f for f in group if f[0] not in self.sel[3] and engine.unchanged(f)), None)
            err = self.check_dup(p)
            if self.dry:
                print(clean_text(f"would link {short(p)}" + (f"  ({err})" if err else f" to {short(keep[0])}")))
                continue
            errors = [err] if err else engine.link_copy(keep[0], p)
            for e in errors:
                print("  skipped: " + clean_text(e))
            if not errors:
                done += 1
                engine.log(f"linked {p} to {keep[0]}")
                self.tree.forget(p, self.sizes.get(p, 0))
                self.drop_dup(p)
        if not self.dry:
            print(f"Linked {done} of {len(paths)}.")
        self.sel[3].clear()

    def drop_dup(self, path):
        groups = [(s, [f for f in g if f[0] != path]) for s, g in self.dups.groups]
        self.dups.groups[:] = [g for g in groups if len(g[1]) > 1]

    def check_dup(self, path):
        """Files may have changed since they were compared: the copy we keep must still be the same."""
        group = next((g for _, g in self.dups.groups if any(f[0] == path for f in g)), None)
        if not group:
            return f"{path}: no other copy is left"
        me = next(f for f in group if f[0] == path)
        keep = [f for f in group if f[0] not in self.sel[3]]
        if not engine.unchanged(me) or not any(engine.unchanged(f) for f in keep):
            return f"{path}: changed since it was compared"

    def do_dev(self):
        items = [i for i in self.dev_items() if i[0] in self.sel[4]]
        paths = [p for i in items for p in i[1]]
        print(f"Delete {human(sum(self.tree.size.get(p, 0) for p in paths))} of generated files:\n")
        for label, ps, idle, note in items:
            print(clean_text(f"  {short(label) if len(ps) == 1 else str(len(ps)) + ' Python cache folders'}"))
        envs = any(os.path.basename(p) in ("venv", ".venv", "env") for p in paths)
        if envs:
            print("\nThis includes virtualenvs. Packages missing from requirements files will be lost.")
        if not self.confirm(envs):
            return print("Nothing was changed.")
        opened = engine.open_paths()
        for p in paths:
            n = self.tree.size.get(p, 0)
            if self.dry:
                print("would delete " + clean_text(short(p)))
                continue
            errors = [f"{p}: in use"] if engine.in_use([p], opened) else engine.delete(p)
            for e in errors[:3]:
                print("  skipped: " + clean_text(e))
            if not errors:
                engine.log(f"deleted {n} {p}")
                self.tree.forget(p, n)
        print("Done.")
        self.sel[4].clear()

    # ---------------------------------------------------------------- main loop
    def main(self, scr):
        curses.curs_set(0)
        curses.use_default_colors()
        for n, colour in enumerate((curses.COLOR_GREEN, curses.COLOR_YELLOW, curses.COLOR_RED, curses.COLOR_CYAN,
                                    curses.COLOR_MAGENTA, curses.COLOR_CYAN), 1):
            curses.init_pair(n, colour, -1)
        for n, (rich, plain) in enumerate(MAP_COLOURS):
            many = curses.COLORS >= 256
            light = many and rich != 240 or plain in (2, 3, 6, 7)
            curses.init_pair(MAP_PAIR + n, 16 if light and many else curses.COLOR_BLACK if light else curses.COLOR_WHITE,
                             rich if many else plain)
        curses.init_pair(PICKED, curses.COLOR_WHITE, curses.COLOR_RED)
        curses.mousemask(curses.BUTTON1_PRESSED)
        curses.mouseinterval(0)
        scr.timeout(200)
        while not self.quit:
            self.start_dups()
            rows = self.rows()
            self.draw(scr, rows)
            c = scr.getch()
            if c != -1 and c != curses.KEY_RESIZE:
                self.key(c, rows, scr)
        self.tree.stop.set()


def run_items(items, root=HOME, dry=False):
    before = shutil.disk_usage(root).free
    need_sudo = any(i.root for i in items) and not dry
    if need_sudo:
        print("\nSystem items need your password.")
    sudo = need_sudo and subprocess.run(["sudo", "-v"]).returncode == 0
    for i in items:
        print(f"\n{i.name}")
        if catalog.still_busy(i):
            print("  skipped: in use")
            continue
        if i.root and not sudo and not dry:
            print("  skipped: no administrator access")
            continue
        errors = []
        for p in i.paths:
            if i.recheck and not i.recheck(p):
                print(clean_text(f"  skipped, now in use or changed: {short(p)}"))
            elif dry:
                try:
                    print(clean_text(f"  would delete {short(engine.guard(p))}"))
                except (engine.Refused, OSError) as e:
                    print(clean_text(f"  would skip: {e}"))
            else:
                errors += engine.delete(p)
        for db in i.compact:
            print(clean_text(f"  {'would compact' if dry else 'compacting'} {short(db)}"))
            if not dry:
                errors += catalog.vacuum(db)
        for cmd in i.cmds:
            print("  $ " + " ".join(cmd))
            if not dry and subprocess.run(cmd).returncode:
                errors.append(f"{' '.join(cmd[:4])} did not finish")
        for e in errors[:5]:
            print(clean_text(f"  skipped: {e}"))
        if len(errors) > 5:
            print(f"  ... and {len(errors) - 5} more")
        if not dry:
            engine.log(f"cleaned '{i.name}' (estimated {i.size} bytes, {len(errors)} skipped)")
    if not dry:
        os.sync()
        print(f"\nFree space went up by {human(max(0, shutil.disk_usage(root).free - before))}.")
