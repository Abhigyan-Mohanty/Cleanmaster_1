"""Scanning, measuring and (guarded) deletion. No UI and no knowledge of specific apps."""
import filecmp
import hashlib
import os
import re
import shutil
import stat
import subprocess
import threading
import time
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor

HOME = os.path.realpath(os.path.expanduser("~"))
TEMP_ROOTS = ("/tmp", "/var/tmp")
STATE = os.path.join(HOME, ".local/state/cleanmaster")
MiB = 1 << 20

# Never deletable themselves, nor is any folder that contains one of them.
PROTECTED = [os.path.join(HOME, p) for p in (
    "Desktop Documents Downloads Music Pictures Videos Public Templates Work Media Applications AppImages "
    ".cache .config .local .local/bin .local/lib .local/opt .local/share .local/state .local/share/applications "
    ".local/share/Trash .local/share/Trash/files .local/share/Trash/info .local/share/Steam .local/share/flatpak "
    ".local/share/claude .mozilla .thunderbird .var .var/app .claude .bashrc .profile .steam").split()]
# Nothing inside these is ever touched.
SECRET = [os.path.join(HOME, p) for p in
          (".ssh", ".gnupg", ".password-store", ".pki", ".local/share/keyrings", ".local/share/kwalletd")]


class Refused(Exception):
    pass


def human(n):
    if n is None:
        return "?"
    for unit in ("B", "K", "M", "G"):
        if abs(n) < 1024:
            return f"{n:.0f}{unit}" if unit in "BK" else f"{n:.1f}{unit}"
        n /= 1024
    return f"{n:.1f}T"


def inside(path, root):
    return path.startswith(root.rstrip("/") + "/")


def user_dirs():
    try:
        with open(os.path.join(HOME, ".config/user-dirs.dirs")) as f:
            return [m.replace("$HOME", HOME).rstrip("/") for m in re.findall(r'^XDG_\w+="(.+)"', f.read(), re.M)]
    except OSError:
        return []


def mountpoints():
    out = []
    try:
        with open("/proc/self/mountinfo") as f:
            for line in f:
                out.append(re.sub(r"\\(\d{3})", lambda m: chr(int(m[1], 8)), line.split()[4]))
    except OSError:
        pass
    return out


def guard(path):
    """Return the canonical path if it may be deleted; raise Refused otherwise."""
    path = os.path.abspath(path)
    full = os.path.join(os.path.realpath(os.path.dirname(path)), os.path.basename(path))
    if full != path and not any(inside(full, r) for r in (HOME, *TEMP_ROOTS)):
        raise Refused(f"{path}: leads outside the home folder through a symlink")
    if not any(inside(full, r) for r in (HOME, *TEMP_ROOTS)):
        raise Refused(f"{path}: outside the home and temp folders")
    for s in SECRET:
        if full == s or inside(full, s) or inside(s, full):
            raise Refused(f"{path}: holds keys or passwords")
    for p in PROTECTED + user_dirs():
        if full == p or inside(p, full):
            raise Refused(f"{path}: protected folder")
    for m in mountpoints():
        if m == full or inside(m, full):
            raise Refused(f"{path}: something is mounted there")
    if os.lstat(full).st_uid != os.getuid():
        raise Refused(f"{path}: owned by another user")
    return full


def delete(path):
    """Permanently delete one path. Symlinks are unlinked, never followed. Returns error strings."""
    errors = []
    try:
        full = guard(path)
        if stat.S_ISDIR(os.lstat(full).st_mode):
            shutil.rmtree(full, onerror=lambda f, p, e: errors.append(f"{p}: {e[1].strerror or e[1]}"))
        else:
            os.unlink(full)
    except FileNotFoundError:
        pass
    except (Refused, OSError) as e:
        errors.append(str(e))
    return errors


def trash(path):
    """Move to the desktop Trash (undoable). Returns error strings."""
    try:
        full = guard(path)
    except (Refused, OSError) as e:
        return [str(e)]
    r = subprocess.run(["gio", "trash", "--", full], capture_output=True, text=True)
    return [r.stderr.strip() or f"{path}: could not move to Trash"] if r.returncode or os.path.lexists(full) else []


def link_copy(keep, copy):
    """Replace `copy` by a hard link to `keep`: both names stay, the data is stored once."""
    try:
        keep, copy = guard(keep), guard(copy)
        before = os.lstat(copy)
        if not (stat.S_ISREG(before.st_mode) and stat.S_ISREG(os.lstat(keep).st_mode)):
            return [f"{copy}: not a regular file"]
        if before.st_dev != os.lstat(keep).st_dev:
            return [f"{copy}: on another disk"]
        if not filecmp.cmp(keep, copy, shallow=False):
            return [f"{copy}: no longer identical"]
        temp = f"{copy}.cleanmaster-{os.getpid()}"
        os.link(keep, temp)
        now = os.lstat(copy)
        if (now.st_mtime_ns, now.st_size, now.st_ino) != (before.st_mtime_ns, before.st_size, before.st_ino):
            os.unlink(temp)
            return [f"{copy}: changed while it was compared"]
        os.replace(temp, copy)   # atomic: the name never disappears
    except (Refused, OSError) as e:
        return [str(e)]
    return []


def log(text):
    os.makedirs(STATE, exist_ok=True)
    with open(os.path.join(STATE, "history.log"), "a") as f:
        f.write(f"{time.strftime('%F %T')}  {text}\n")


def measure(paths, want=None):
    """Bytes that deleting `paths` would really free.

    Uses allocated blocks, stays on one filesystem, and leaves out files that are hard-linked from
    somewhere else (uv links its cache into venvs, so a plain `du` over-promises)."""
    total, linked, stack = 0, {}, []

    def add(st):
        nonlocal total
        if st.st_nlink > 1 and not stat.S_ISDIR(st.st_mode):
            k = (st.st_dev, st.st_ino)
            linked[k] = [linked.get(k, [0])[0] + 1, st.st_nlink, st.st_blocks * 512]
        else:
            total += st.st_blocks * 512

    for p in paths:
        try:
            st = os.lstat(p)
        except OSError:
            continue
        if stat.S_ISDIR(st.st_mode):
            stack.append((p, st.st_dev))
        if want is None or (not stat.S_ISDIR(st.st_mode) and want(p)):
            add(st)
    while stack:
        d, dev = stack.pop()
        try:
            with os.scandir(d) as it:
                for e in it:
                    try:
                        st = e.stat(follow_symlinks=False)
                    except OSError:
                        continue
                    isdir = stat.S_ISDIR(st.st_mode)
                    if isdir:
                        if st.st_dev != dev:
                            continue
                        stack.append((e.path, dev))
                    if want is None or (not isdir and want(e.path)):
                        add(st)
        except OSError:
            continue
    return total + sum(size for seen, links, size in linked.values() if seen >= links)


def open_paths():
    """Every file, working directory and program that a readable process currently holds."""
    out = set()
    for pid in filter(str.isdigit, os.listdir("/proc")):
        base = f"/proc/{pid}"
        links = [f"{base}/cwd", f"{base}/exe"]
        try:
            links += [f"{base}/fd/{f}" for f in os.listdir(f"{base}/fd")]
        except OSError:
            pass
        for link in links:
            try:
                t = os.readlink(link)
            except OSError:
                continue
            if t.startswith("/") and not t.startswith(("/dev/", "/proc/")):
                out.add(t.removesuffix(" (deleted)"))
    return out


def in_use(roots, opened):
    roots = [os.path.realpath(r) for r in roots]
    return any(o == r or inside(o, r) for o in opened for r in roots)


def stale(path, days, opened=()):
    """True if it is ours, unused, and nothing inside it was changed in `days` days.

    ctime is checked as well as mtime because unpacked files often keep an old mtime. Anything with
    a socket or pipe inside is treated as live."""
    cutoff = time.time() - days * 86400
    try:
        st = os.lstat(path)
        if st.st_uid != os.getuid() or in_use([path], opened):
            return False
        stack = [path]
        while stack:
            p = stack.pop()
            st = os.lstat(p)
            if max(st.st_mtime, st.st_ctime) > cutoff or stat.S_ISSOCK(st.st_mode) or stat.S_ISFIFO(st.st_mode):
                return False
            if stat.S_ISDIR(st.st_mode):
                stack += [e.path for e in os.scandir(p)]
    except OSError:
        return False
    return True


# ---------------------------------------------------------------- whole-tree scan (one pass, many views)

ALWAYS_JUNK = {"__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache"}
# folder name -> files next to it that prove it is generated
BY_SIBLING = {"node_modules": {"package.json"}, ".next": {"package.json"}, ".nuxt": {"package.json"},
              ".parcel-cache": {"package.json"}, ".turbo": {"package.json"}, "target": {"Cargo.toml", "pom.xml"},
              ".pio": {"platformio.ini"}, ".gradle": {"build.gradle", "build.gradle.kts", "settings.gradle"},
              ".dart_tool": {"pubspec.yaml"}, ".godot": {"project.godot"}, ".tox": {"tox.ini", "pyproject.toml"},
              ".zig-cache": {"build.zig"}, "zig-cache": {"build.zig"}}
# folder name -> file inside it that proves it is generated
BY_CONTENT = {".venv": "pyvenv.cfg", "venv": "pyvenv.cfg", "env": "pyvenv.cfg",
              "build": "CMakeCache.txt", "cmake-build-debug": "CMakeCache.txt", "cmake-build-release": "CMakeCache.txt"}


def artifact(name, siblings, path):
    if name in ALWAYS_JUNK:
        return True
    if name in BY_SIBLING:
        return bool(BY_SIBLING[name] & siblings)
    return name in BY_CONTENT and os.path.isfile(os.path.join(path, BY_CONTENT[name]))


class Tree:
    """Walks a folder once and feeds the Explore, Big files, Duplicates and Dev junk views."""

    def __init__(self, root):
        self.root = root
        self.stop = threading.Event()
        self.done = False
        self.files = 0
        self.size = {}
        self.kids = defaultdict(list)
        self.big = []        # (size, path, mtime, (dev, ino), apparent size)
        self.artifacts = []  # (path, project last-changed time)

    def run(self):
        dev = os.lstat(self.root).st_dev
        order, parent, seen = [], {}, set()
        # `plain`: no hidden folder on the way here, so it is a project and not an installed app
        stack = [(self.root, True)]
        while stack and not self.stop.is_set():
            d, plain = stack.pop()
            order.append(d)
            total, subdirs, names, newest = 0, [], set(), 0
            try:
                with os.scandir(d) as it:
                    for e in it:
                        try:
                            st = e.stat(follow_symlinks=False)
                        except OSError:
                            continue
                        if stat.S_ISDIR(st.st_mode):
                            if st.st_dev == dev:
                                total += st.st_blocks * 512
                                subdirs.append((e.name, e.path))
                            continue
                        names.add(e.name)
                        newest = max(newest, st.st_mtime)
                        self.files += 1
                        key = (st.st_dev, st.st_ino)
                        if st.st_nlink > 1:
                            if key in seen:
                                continue
                            seen.add(key)
                        size = st.st_blocks * 512
                        total += size
                        if size >= MiB and stat.S_ISREG(st.st_mode):
                            self.big.append((size, e.path, st.st_mtime, key, st.st_size))
            except OSError:
                pass
            self.size[d] = total
            for name, path in subdirs:
                parent[path] = d
                self.kids[d].append(path)
                junk = plain and inside(path, HOME) and artifact(name, names, path)
                if junk:
                    self.artifacts.append((path, newest))
                stack.append((path, plain and not junk and not name.startswith(".")))
        for d in reversed(order):   # children always come after their parent in `order`
            if d in parent:
                self.size[parent[d]] += self.size[d]
        self.big.sort(reverse=True)
        self.done = True

    def forget(self, path, size):
        """Drop a removed path from the results without walking everything again."""
        gone = lambda p: p == path or inside(p, path)
        self.big = [b for b in self.big if not gone(b[1])]
        self.artifacts = [a for a in self.artifacts if not gone(a[0])]
        d = os.path.dirname(path)
        if path in self.kids.get(d, ()):
            self.kids[d].remove(path)
        while d in self.size:
            self.size[d] -= size
            if d == self.root:
                break
            d = os.path.dirname(d)


def digest(path, partial, stop=None):
    h = hashlib.blake2b(digest_size=16)
    with open(path, "rb", buffering=0) as f:
        if partial:
            h.update(f.read(16384))
            f.seek(max(0, os.fstat(f.fileno()).st_size - 16384))
            h.update(f.read(16384))
        else:
            while chunk := f.read(4 * MiB):
                if stop and stop.is_set():
                    raise OSError("cancelled")
                h.update(chunk)
            # do not leave gigabytes of media behind in the page cache
            os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)
    return h.digest()


# Copies inside these belong to programs; removing one breaks the program.
MANAGED = {"node_modules", "site-packages", "venv", "steamapps", "drive_c", "games", "Games"}


class Duplicates:
    """size -> first and last 16 KiB -> full BLAKE2b, so only real candidates are read in full."""

    def __init__(self, tree):
        self.tree = tree
        self.stop = tree.stop
        self.groups = []   # (size, [(path, mtime, (dev, ino), apparent size), ...]) oldest first
        self.stage = "waiting for the scan"
        self.done = False

    def _split(self, groups, partial, found=None):
        flat = [(k, f) for k, g in enumerate(groups) for f in g]

        def one(item):
            if self.stop.is_set():
                return None
            try:
                return digest(item[1][0], partial, self.stop)
            except OSError:
                return None
        out, last = defaultdict(list), dict((k, n) for n, (k, _) in enumerate(flat))
        total, read = sum(f[3] for _, f in flat), 0
        with ThreadPoolExecutor(4) as pool:
            for n, ((k, f), h) in enumerate(zip(flat, pool.map(one, flat))):
                read += f[3]
                self.stage = (f"quick check {n + 1}/{len(flat)}" if partial
                              else f"full check {human(read)} of {human(total)}")
                if h:
                    out[k, h].append(f)
                if found and n == last[k]:   # this size group is finished: show it straight away
                    found([g for (kk, _), g in out.items() if kk == k and len(g) > 1])
        return [g for g in out.values() if len(g) > 1]

    def run(self):
        by_size = defaultdict(list)
        for _, path, mtime, key, size in self.tree.big:
            parts = os.path.relpath(path, self.tree.root).split("/")
            if inside(path, HOME) and not any(p.startswith(".") or p in MANAGED for p in parts[:-1]):
                by_size[size].append((path, mtime, key, size))
        groups = self._split([g for g in by_size.values() if len(g) > 1], True)
        groups.sort(key=lambda g: -g[0][3] * (len(g) - 1))   # biggest savings first
        self._split(groups, False, lambda new: self.groups.extend(
            (g[0][3], sorted(g, key=lambda f: (f[1], len(f[0])))) for g in new))
        self.done = True


def unchanged(f):
    path, mtime, key, size = f
    try:
        st = os.lstat(path)
    except OSError:
        return False
    return (st.st_mtime, (st.st_dev, st.st_ino), st.st_size) == (mtime, key, size)
