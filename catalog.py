"""What is known to pile up on a Linux Mint / Ubuntu machine, and the right way to remove each thing."""
import glob
import os
import re
import shutil
import sqlite3
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field

import engine
from engine import HOME, MiB

SAFE, COST, REVIEW, RISKY, EXTREME = range(5)
LEVELS = ("safe", "costs", "review", "risky", "extreme")
# A mode shows every item up to its level.
MODES = ("Gentle", "Standard", "Deep", "Aggressive", "Extreme")
JOURNAL_KEEP, JOURNAL_MIN = 200 * MiB, 50 * MiB
INSTALLERS = (".deb", ".rpm", ".iso", ".img", ".appimage", ".run", ".exe", ".msi")
INSTALLER_DAYS = 7
TEMP_DAYS = 3


@dataclass
class Item:
    group: str
    name: str
    level: int
    note: str
    paths: list = field(default_factory=list)    # deleted exactly as listed at scan time
    cmds: list = field(default_factory=list)     # argv lists, never a shell; a leading "sudo" needs a password
    size: int | None = None                      # None = cannot be known without running it
    watch: list = field(default_factory=list)    # if a process has a file open below these, it is in use
    app: str = ""                                # flatpak id
    busy: bool = False
    compact: list = field(default_factory=list)  # SQLite files to shrink; nothing in them is deleted
    recheck: object = None                       # called with each path just before deletion

    @property
    def root(self):
        return any(c[0] == "sudo" for c in self.cmds)

    @property
    def key(self):
        return self.group, self.name


def h(*parts):
    return os.path.join(HOME, *parts)


def out(*argv, timeout=30):
    try:
        env = {**os.environ, "LC_ALL": "C"}
        return subprocess.run(argv, capture_output=True, text=True, timeout=timeout, env=env,
                              stdin=subprocess.DEVNULL).stdout
    except (OSError, subprocess.TimeoutExpired):
        return ""


def contents(*dirs):
    found = []
    for d in dirs:
        if not os.path.islink(d):
            try:
                found += [e.path for e in os.scandir(d)]
            except OSError:
                pass
    return found


def existing(*patterns):
    return [p for pat in patterns for p in sorted(glob.glob(pat)) if not os.path.islink(p)]


# ------------------------------------------------------------------ files in the home folder

def unused_pages(db):
    """Bytes that VACUUM would give back, read from the SQLite header without opening the database."""
    try:
        with open(db, "rb") as f:
            head = f.read(100)
    except OSError:
        return 0
    if len(head) < 100 or not head.startswith(b"SQLite format 3\0"):
        return 0
    page = int.from_bytes(head[16:18], "big")
    return int.from_bytes(head[36:40], "big") * (65536 if page == 1 else page)


def vacuum(db):
    try:
        engine.guard(db)
        con = sqlite3.connect(db, timeout=1)
        try:
            con.execute("VACUUM")
        finally:
            con.close()
    except (engine.Refused, OSError, sqlite3.Error) as e:
        return [f"{db}: {e}"]
    return []


def databases():
    places = [(name, h(".config", folder), ("*/*", "*")) for name, folder in BROWSERS.items()]
    places += [("Firefox", h(".mozilla/firefox"), ("*/*.sqlite",)), ("Thunderbird", h(".thunderbird"), ("*/*.sqlite",))]
    for name, base, patterns in places:
        dbs = [p for p in existing(*(f"{glob.escape(base)}/{q}" for q in patterns))
               if os.path.isfile(p) and unused_pages(p) >= MiB // 4]
        yield Item("Browsers", f"{name} databases (compact)", COST, "Closes the gaps left by deleted history. No entries "
                   "are lost. Can take a minute.", size=sum(map(unused_pages, dbs)), watch=[base], compact=dbs)

CHROMIUM_JUNK = ("Cache", "Code Cache", "GPUCache", "ShaderCache", "GrShaderCache", "GraphiteDawnCache",
                 "DawnCache", "DawnGraphiteCache", "GPUPersistentCache", "BrowserMetrics", "DeferredBrowserMetrics", "DawnWebGPUCache", "Crash Reports", "Crashpad/completed")
BROWSERS = {"Brave": "BraveSoftware", "Chrome": "google-chrome", "Chromium": "chromium", "Edge": "microsoft-edge",
            "Vivaldi": "vivaldi", "Opera": "opera"}
KNOWN_CACHE = {"thumbnails", "nvidia", "mesa_shader_cache", "mesa_shader_cache_db", "radv_builtin_shaders", "uv", "pip",
               "mozilla", "thunderbird", "arduino", "yarn", "go-build", "huggingface", "torch", *BROWSERS.values()}
# Seen on Mint and confirmed to hold only things their app rebuilds. Any other ~/.cache folder is "review".
DISPOSABLE = {"rhythmbox", "mintinstall", "flatpak", "fontconfig", "cura", "Ultimaker B.V.", "matplotlib", "mpv", "nvim",
              "gstreamer-1.0", "Webcamoid", "cs_backgrounds", "cs_themes", "neo_compiler_cache", "cinnamon", "ibus",
              "claude-cli-nodejs", "evolution", "kicad", "tree-sitter", "vlc", "gnome-software", "typescript",
              "node-gyp", "electron", "ms-playwright", "pre-commit", "babl", "gegl-0.4", "shotwell"}


def browsers():
    for name, folder in BROWSERS.items():
        conf, cache = h(".config", folder), h(".cache", folder)
        profiles = [conf, conf + "/*", conf + "/*/*"]
        junk = existing(*(f"{glob.escape(conf)}{p[len(conf):]}/{j}" for p in profiles for j in CHROMIUM_JUNK))
        yield Item("Browsers", f"{name} cache", SAFE, "Pages load a little slower once. Logins, history, bookmarks and "
                   "extensions are untouched.", contents(cache) + junk, watch=[conf])
        yield Item("Browsers", f"{name} downloaded components", COST, "Installer copies and on-device AI models. The "
                   "browser downloads what it needs again.",
                   existing(*(f"{glob.escape(conf)}/{j}" for j in ("component_crx_cache", "extensions_crx_cache",
                              "optimization_guide_model_store", "OptGuideOnDeviceModel"))), watch=[conf])
        yield Item("Browsers", f"{name} offline site data", REVIEW, "Service-worker storage. Web apps you use offline "
                   "lose unsynced offline content.",
                   existing(*(f"{glob.escape(conf)}{p[len(conf):]}/Service Worker/CacheStorage" for p in profiles)),
                   watch=[conf])
    yield Item("Browsers", "Firefox cache", SAFE, "Pages load a little slower once. Profile data is untouched.",
               contents(h(".cache/mozilla")), watch=[h(".mozilla"), h(".cache/mozilla")])
    yield Item("Browsers", "Thunderbird cache", SAFE, "Mail and settings are untouched.",
               contents(h(".cache/thunderbird")), watch=[h(".thunderbird")])


def apps():
    for conf in sorted(glob.glob(glob.escape(h(".config")) + "/*/")):
        conf, name = conf.rstrip("/"), os.path.basename(conf.rstrip("/"))
        if name in BROWSERS.values() or not (os.path.isdir(conf + "/Code Cache") or os.path.isdir(conf + "/GPUCache")):
            continue
        yield Item("App caches", f"{name} (Electron)", SAFE, "Built-in browser cache of a desktop app. Settings and "
                   "chats are kept.", existing(*(f"{glob.escape(conf)}/{j}" for j in CHROMIUM_JUNK)), watch=[conf])
    for d in existing(glob.escape(h(".var/app")) + "/*/cache"):
        app = d.split("/")[-2]
        yield Item("App caches", f"{app} (Flatpak)", SAFE, "Cache folder of a Flatpak app. Its data and config live "
                   "elsewhere.", contents(d), watch=[os.path.dirname(d)], app=app)
    for d in existing(glob.escape(h(".cache")) + "/*"):
        name = os.path.basename(d)
        if name in KNOWN_CACHE or not os.path.isdir(d):
            continue
        odd = next((m for m in ("pyvenv.cfg", ".git", "bin") if os.path.lexists(os.path.join(d, m))), None)
        note = (f"Contains '{odd}': it looks like a working install, not a cache. Something may depend on it." if odd
                else "Its app rebuilds or downloads this again." if name in DISPOSABLE
                else "Not a cache this tool knows. Cache folders should be disposable, but look inside first.")
        yield Item("App caches", f"~/.cache/{name}", COST if name in DISPOSABLE and not odd else REVIEW, note, [d], watch=[d])
    yield Item("App caches", "Thumbnails", SAFE, "The file manager draws them again when needed.",
               contents(h(".cache/thumbnails")))


def graphics():
    yield Item("Graphics", "NVIDIA shader cache", COST, "Compiled shaders for the MX330. Games and CUDA programs stutter "
               "or start slowly once while it is rebuilt.",
               contents(h(".cache/nvidia"), h(".nv")))
    yield Item("Graphics", "Mesa shader cache", COST, "Compiled shaders for the Intel GPU, which draws the desktop. "
               "Rebuilt on use.", contents(*existing(glob.escape(h(".cache")) + "/mesa_shader_cache*")))
    steam = h(".local/share/Steam")
    yield Item("Graphics", "Steam shader cache", COST, "Per-game shaders. Steam downloads or compiles them again.",
               contents(steam + "/steamapps/shadercache"), watch=[steam])
    yield Item("Graphics", "Steam logs and web cache", SAFE, "Logs, crash dumps and store page cache. Games are untouched.",
               contents(steam + "/logs", steam + "/dumps", steam + "/appcache/httpcache", steam + "/config/htmlcache/Cache"),
               watch=[steam])


    # Prefixes hold saves. Ids of 2^31 and up are non-Steam games added by hand; they never have a manifest.
    libs = [steam + "/steamapps"]
    if all(os.path.isdir(d + "/compatdata") for d in libs):
        orphans = [p for p in existing(glob.escape(libs[0]) + "/compatdata/*")
                   if os.path.basename(p).isdigit() and 0 < int(os.path.basename(p)) < 2**31
                   and not os.path.exists(f"{libs[0]}/appmanifest_{os.path.basename(p)}.acf")]
        yield Item("Graphics", "Proton data of removed games", RISKY, "Windows folders of Steam games that are not "
                   "installed here. SAVES that are not in Steam Cloud are lost.", orphans, watch=[steam])


def developer():
    if shutil.which("uv") and os.path.isdir(h(".cache/uv")):
        yield Item("Developer", "uv cache", COST, "Downloaded again on the next install. The size leaves out files that "
                   "your virtualenvs still share, because deleting those frees nothing.",
                   [], [["uv", "cache", "clean"]], engine.measure([h(".cache/uv")]))
    yield Item("Developer", "pip cache", SAFE, "Downloaded again if needed.", contents(h(".cache/pip")))
    yield Item("Developer", "npm cache and logs", SAFE, "Downloaded again if needed.",
               existing(h(".npm/_cacache"), h(".npm/_logs"), h(".npm/_npx")))
    yield Item("Developer", "Yarn cache", SAFE, "Downloaded again if needed.", contents(h(".cache/yarn")))
    yield Item("Developer", "Arduino downloads and builds", SAFE, "Installer archives of cores you already have, plus "
               "build cache. Boards and libraries stay installed.",
               contents(h(".arduino15/staging"), h(".cache/arduino")))
    yield Item("Developer", "PlatformIO / ESP-IDF downloads", SAFE, "Installer archives only.",
               contents(h(".platformio/.cache"), h(".espressif/dist")))
    yield Item("Developer", "Cargo registry cache", SAFE, "Crates are downloaded again if needed.",
               existing(h(".cargo/registry/cache"), h(".cargo/registry/src"), h(".cargo/git/checkouts")))
    yield Item("Developer", "Gradle caches", COST, "Next Android/Java build re-downloads its dependencies.",
               existing(h(".gradle/caches"), h(".gradle/daemon")), watch=[h(".gradle")])
    if shutil.which("go"):
        yield Item("Developer", "Go build and module cache", COST, "Downloaded and rebuilt when needed.", [],
                   [["go", "clean", "-cache", "-modcache"]], engine.measure([h(".cache/go-build"), h("go/pkg/mod")]))
    if shutil.which("pnpm"):
        yield Item("Developer", "pnpm unused packages", SAFE, "Only packages no project uses.", [],
                   [["pnpm", "store", "prune"]])
    if shutil.which("docker"):
        yield Item("Developer", "Docker unused data", COST, "Stopped containers, dangling images, unused networks and "
                   "build cache. Volumes and tagged images are kept.", [], [["docker", "system", "prune"]])
    if shutil.which("podman"):
        yield Item("Developer", "Podman unused data", COST, "Stopped containers and dangling images. Volumes are kept.",
                   [], [["podman", "system", "prune"]])
    for tool in ("docker", "podman"):
        if shutil.which(tool):
            yield Item("Developer", f"{tool.capitalize()}: all images and volumes", EXTREME, "Everything no running "
                       "container uses, INCLUDING VOLUMES, which hold databases and other data.", [],
                       [[tool, "system", "prune", "--all", "--volumes"]])
    yield Item("Developer", "AI model downloads", REVIEW, "Hugging Face, PyTorch and Ollama models. Large to download again.",
               existing(h(".cache/huggingface"), h(".cache/torch"), h(".ollama/models")))
    versions = sorted(existing(glob.escape(h(".local/share/claude/versions")) + "/*"), key=os.path.getmtime)
    active = os.path.realpath(h(".local/bin/claude"))
    yield Item("Developer", "Old Claude Code versions", COST, "Keeps the active version, the one before it, and any that "
               "is running.", [p for p in versions[:-2] if p != active],
               recheck=lambda p: not engine.in_use([p], engine.open_paths()))


def personal(opened):
    files = contents(h(".local/share/Trash/files"))
    top = ", ".join(os.path.basename(p) for p in files[:4]) + (" ..." if len(files) > 4 else "")
    yield Item("Yours", f"Trash ({len(files)} items)", REVIEW, f"Gone for good once emptied. Contains: {top}",
               files + contents(h(".local/share/Trash/info"), h(".local/share/Trash/expunged")))
    downloads = next((d for d in engine.user_dirs() if d.endswith("Downloads")), h("Downloads"))
    old = [p for p in contents(downloads) if p.lower().endswith(INSTALLERS) and os.path.isfile(p)
           and time.time() - os.path.getmtime(p) > INSTALLER_DAYS * 86400]
    yield Item("Yours", f"Old installers in Downloads ({len(old)})", REVIEW, f"Older than {INSTALLER_DAYS} days: "
               + ", ".join(map(os.path.basename, old[:4])), old)
    apps_now = set(out("flatpak", "list", "--app", "--columns=application").split()) if shutil.which("flatpak") else set()
    if apps_now:   # an empty answer means flatpak failed, not that every app is gone
        left = [p for p in contents(h(".var/app")) if os.path.basename(p) not in apps_now]
        yield Item("Yours", f"Data of removed Flatpak apps ({len(left)})", REVIEW, "Settings, logins and files of apps "
                   "you uninstalled: " + ", ".join(map(os.path.basename, left[:5])), left, watch=left)
    temp = [p for p in contents(*engine.TEMP_ROOTS) if engine.stale(p, TEMP_DAYS, opened)]
    yield Item("Yours", f"Temp files over {TEMP_DAYS} days old", SAFE, "Your own leftovers in /tmp and /var/tmp that "
               "nothing has open and nothing has changed since.", temp,
               recheck=lambda p: engine.stale(p, TEMP_DAYS, engine.open_paths()))
    yield Item("Yours", "Old session logs", SAFE, "X session error logs from earlier logins.",
               existing(h(".xsession-errors.old"), h(".local/share/xorg/*.old")))


# ------------------------------------------------------------------ system (needs sudo)

ROTATED = re.compile(r".*\.(gz|xz|old|[0-9]+)$")


def dpkg(*patterns):
    rows = [l.split() for l in out("dpkg-query", "-W", "-f=${db:Status-Abbrev} ${Package} ${Installed-Size}\n",
                                   *patterns).splitlines()]
    return {r[1]: int(r[2]) * 1024 for r in rows if len(r) == 3 and r[0] == "ii" and r[2].isdigit()}


def simulate(*args):
    """(removed, installed) package names if apt-get were run with these arguments."""
    text = out("apt-get", "-s", *args)
    grab = lambda verb: {p.split(":")[0] for p in re.findall(rf"^{verb} (\S+)", text, re.M)}
    return grab("(?:Remv|Purg)"), grab("Inst")


def old_kernels(installed, running, keep=2):
    """Packages of kernels that are neither running nor among the `keep` newest."""
    version = lambda v: tuple(map(int, re.split(r"[.-]", v)))
    found = {m[1] for p in installed if (m := re.fullmatch(r"linux-image-(?:unsigned-)?(\d+\.\d+\.\d+-\d+)-\w+", p))}
    current = next((v for v in found if running.startswith(v + "-")), None)
    if current is None:   # a kernel we cannot identify is running: touch nothing
        return [], []
    old = sorted(found - {current, *sorted(found, key=version)[-keep:]}, key=version)
    return old, sorted(p for p in installed if any(re.search(rf"-{re.escape(v)}(?!\d)", p) for v in old))


def system():
    find = lambda *a: ["sudo", "find", *a]
    yield Item("System", "APT package archives", SAFE, "Installers of packages that are already installed.", [],
               [["sudo", "apt-get", "clean"]], engine.measure(
                   existing("/var/cache/apt/archives/*.deb", "/var/cache/apt/archives/partial/*", "/var/cache/apt/*.bin")))
    size = engine.measure(["/var/log/journal"])
    yield Item("System", "System journal over 200 MB", SAFE, "Keeps the newest 200 MB of logs.", [],
               [["sudo", "journalctl", "--rotate", f"--vacuum-size={JOURNAL_KEEP // MiB}M"]], max(0, size - JOURNAL_KEEP))
    yield Item("System", "System journal over 50 MB", REVIEW, "Keeps only the newest 50 MB: too little to look into an "
               "older freeze or crash.", [],
               [["sudo", "journalctl", "--rotate", f"--vacuum-size={JOURNAL_MIN // MiB}M"]],
               max(0, min(size, JOURNAL_KEEP) - JOURNAL_MIN))
    yield Item("System", "APT package lists", COST, "Update Manager downloads them again at its next refresh (or run "
               "sudo apt update). Until then nothing new can be installed.", [],
               [find("/var/lib/apt/lists", "-xdev", "-type", "f", "!", "-name", "lock", "-delete")],
               engine.measure(["/var/lib/apt/lists"], lambda p: not p.endswith("/lock")))
    yield from filesystem()
    yield Item("System", "Rotated logs", COST, "Older, already archived logs in /var/log. Current logs stay.", [],
               [find("/var/log", "-xdev", "-regextype", "posix-extended", "-type", "f", "!", "-path", "/var/log/journal/*",
                     "-regex", ROTATED.pattern[:-1], "-delete")],
               engine.measure(["/var/log"], lambda p: ROTATED.match(p) and not p.startswith("/var/log/journal/")))
    dumps = existing("/var/lib/systemd/coredump/core.*", "/var/crash/*")
    who = {os.path.basename(p).split(".")[1] for p in dumps if "/coredump/" in p}
    yield Item("System", "Crash dumps", COST, "Memory images of crashed programs, only useful for debugging. From: "
               + ", ".join(sorted(who)[:8]), [],
               [find(d, "-xdev", "-mindepth", "1", "-type", "f", "-delete")
                for d in ("/var/lib/systemd/coredump", "/var/crash") if os.path.isdir(d)], engine.measure(dumps))
    left = existing("/var/tmp/mkinitramfs*")
    busy = any(c in out("ps", "-eo", "comm=").split() for c in ("update-initramfs", "mkinitramfs", "dpkg"))
    yield Item("System", "Failed initramfs builds", SAFE, "Left in /var/tmp when a kernel update was interrupted. Only "
               "those older than a day.", [],
               [find("/var/tmp", "-mindepth", "1", "-maxdepth", "1", "-name", "mkinitramfs*", "-user", "root", "-mmin",
                     "+1440", "-exec", "rm", "-rf", "--one-file-system", "--", "{}", "+")],
               engine.measure(left), busy=busy)

    removed, _ = simulate("autoremove")
    if removed:
        sizes = dpkg(*removed)
        vital = [p for p in removed if re.match(r"(nvidia-|cinnamon|mint-meta|xorg|xserver|network-manager|grub|linux-)", p)]
        note = "No longer needed by anything installed: " + ", ".join(sorted(removed)[:6])
        if vital:
            note = "LOOK CLOSELY, this includes: " + ", ".join(sorted(vital)[:6])
        yield Item("System", f"Orphaned packages ({len(removed)})", REVIEW if vital else COST, note + ". apt asks again.",
                   [], [["sudo", "apt-get", "autoremove"]], sum(sizes.values()))
    installed = dpkg("linux-*")
    done = []
    for keep, level, title, note in (
            (2, REVIEW, "Old kernels", "Keeps the running kernel and the two newest. Remove only if the current one works "
             "well."),
            (1, EXTREME, "Fallback kernels too", "Keeps only the running and the newest kernel. If that is the same one and "
             "it stops booting, YOU NEED A USB STICK to repair the PC.")):
        versions, packages = old_kernels(installed, os.uname().release, keep)
        if not packages or packages == done:
            continue
        done = packages
        gone, added = simulate("purge", *packages)
        if gone and gone <= set(packages) and not added:
            boot = engine.measure([p for v in versions for p in glob.glob(f"/boot/*-{v}-*")])
            yield Item("System", f"{title}: " + ", ".join(versions), level, note + " apt asks again.",
                       [], [["sudo", "apt-get", "purge", *packages]], sum(installed[p] for p in packages) + boot)
    rows = [l.split() for l in out("snap", "list", "--all").splitlines() if "disabled" in l] if shutil.which("snap") else []
    if rows:
        yield Item("System", f"Old snap revisions ({len(rows)})", SAFE, "Superseded versions that snapd keeps for rollback.",
                   [], [["sudo", "snap", "remove", r[0], f"--revision={r[2]}"] for r in rows],
                   engine.measure([f"/var/lib/snapd/snaps/{r[0]}_{r[2]}.snap" for r in rows]))
    if shutil.which("flatpak"):
        yield Item("System", "Unused Flatpak runtimes", SAFE, "Runtimes no app needs, such as those for an old NVIDIA "
                   "driver. flatpak lists them and asks first.", [], [["flatpak", "uninstall", "--unused"]])


def filesystem():
    """Space that is taken without any junk file: reserved blocks, translations, documentation."""
    fs = os.statvfs("/")
    held, total = (fs.f_bfree - fs.f_bavail) * fs.f_frsize, fs.f_blocks * fs.f_frsize
    src = out("findmnt", "-no", "SOURCE,FSTYPE", "/").split()
    if len(src) == 2 and src[1] == "ext4" and src[0].startswith("/dev/") and shutil.which("tune2fs", path="/usr/sbin:/sbin"):
        spare = held - total // 100
        yield Item("System", "Space reserved for root", RISKY, "ext4 keeps 5% that only root may fill, so the system still "
                   f"works on a full disk. This lowers it to 1%. Deletes nothing. Undo: sudo tune2fs -m 5 {src[0]}", [],
                   [["sudo", "tune2fs", "-m", "1", src[0]]], spare if spare > 512 * MiB else 0)

    codes = re.findall(r"\b([a-z]{2,3})(?=[_.@\s:]|$)", out("locale", "-a") + "\n" + os.environ.get("LANG", "") + "\n"
                       + os.environ.get("LANGUAGE", ""))
    keep = sorted({"en", "C", *codes})
    names = [n for k in keep for n in (k, k + "_*", k + "@*")]
    mine = re.compile("|".join(rf"{re.escape(k)}([_@].*)?" for k in keep))
    dirs = ["/usr/share/locale", "/usr/share/help"]
    gone = [p for p in contents(*dirs) if os.path.isdir(p) and not mine.fullmatch(os.path.basename(p))]
    yield Item("System", "Translations you do not use", EXTREME, f"Keeps {', '.join(k for k in keep if k != 'C')}. Changes "
               "files that belong to packages; updates bring some back, and adding a language later means reinstalling "
               "packages.", [], [["sudo", "find", *dirs, "-xdev", "-mindepth", "1", "-maxdepth", "1", "-type", "d",
                                  *(a for n in names for a in ("!", "-name", n)), "-exec", "rm", "-rf", "--", "{}", "+"]],
               engine.measure(gone))
    yield Item("System", "Package documentation", EXTREME, "Everything in /usr/share/doc except licences. Man pages stay. "
               "Only reinstalling packages brings it back.", [],
               [["sudo", "find", "/usr/share/doc", "-xdev", "-type", "f", "!", "-name", "copyright", "-delete"]],
               engine.measure(["/usr/share/doc"], lambda p: not p.endswith("/copyright") and not os.path.islink(p)))


def scan(add):
    """Find everything, calling add(item) as results arrive. Items with nothing to free are dropped."""
    opened = engine.open_paths()
    running = set(out("flatpak", "ps", "--columns=application").split()) if shutil.which("flatpak") else set()

    def finish(item):
        if item.paths:
            item.size = engine.measure(item.paths)
        if item.size == 0 or not (item.paths or item.cmds or item.compact):
            return
        item.busy = item.busy or item.app in running or bool(item.watch and engine.in_use(item.watch, opened))
        add(item)

    sources = [browsers, databases, apps, graphics, developer, lambda: personal(opened), system]
    with ThreadPoolExecutor(7) as pool:
        for f in [pool.submit(lambda s=s: [finish(i) for i in s()]) for s in sources]:
            f.result()


def still_busy(item):
    if item.app and item.app in out("flatpak", "ps", "--columns=application").split():
        return True
    return bool(item.watch) and engine.in_use(item.watch, engine.open_paths())
