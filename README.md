# Cleanmaster_1

A terminal storage cleaner for this ThinkPad T14 Gen 1 (Intel + MX330, Linux Mint 22.3). It should also work on
other Ubuntu-based systems. Python standard library only, so it still starts when the disk is full.

    ./cleanmaster              the interface
    ./cleanmaster --dry-run    the same, but nothing is changed
    ./cleanmaster --report     print what could be cleaned
    ./cleanmaster --root DIR   look at another folder in tabs 2 to 6
    ./cleanmaster --mode 5     start in another risk mode (also for --report)
    python3 test_cleanmaster.py    safety tests, in a throwaway home folder

`cleanmaster` is the Rust version (source in `rust/`); `cleanmaster-python` is the original it replaced.

Do not start it with sudo. It asks for a password only for items marked `(password)`.

| Tab | Does the job of | What removal means |
|---|---|---|
| 1 Clean | BleachBit, Stacer, apt / journalctl / flatpak / snap | deleted for good |
| 2 Explore | ncdu, QDirStat | moved to Trash |
| 3 Big files | Czkawka "big files" | moved to Trash |
| 4 Duplicates | fclones, jdupes, Czkawka, rmlint | moved to Trash, one copy always stays |
| 5 Dev junk | kondo, npkill | deleted for good |
| 6 Map | WizTree, QDirStat | moved to Trash |

**Map:** the area of a box is its share of the space, and the colour is the file type (for a closed
folder, the type that fills most of it). Move with the arrow keys or click,
Enter or a second click zooms in, `b` goes back. `g` switches between your home and the whole disk (also in Explore).
Folders that only root can read count as empty, and files outside your home can be looked at but not removed.

## Risk modes

Press `+` and `-` in the Clean tab. Each mode adds tools to the ones before it.

| Mode | Adds | Price |
|---|---|---|
| 1 Gentle | Browser, app and thumbnail caches, APT archives, journal over 200 MB, unused Flatpak runtimes, old temp files | None worth mentioning |
| 2 Standard | Crash dumps, rotated logs, APT lists, shader caches, uv/Gradle/Go caches, old Claude Code versions, compacting browser databases | A download, a rebuild, or old logs |
| 3 Deep (default) | Trash, old installers, data of removed Flatpak apps, unknown caches, AI models, old kernels, journal over 50 MB | May be something you want |
| 4 Aggressive | ext4 space reserved for root, Proton data of removed games, linking duplicates (`l` in tab 4) | Lost saves, or less of a safety margin |
| 5 Extreme | Fallback kernels, unused translations, package documentation, all Docker images and volumes | Can leave you with a repair job |

The `s` and `m` shortcuts pick only from modes 1 and 2, whatever mode you are in. The rest is picked one by one and
confirmed by typing DELETE, RISKY or EXTREME.

- **Reserved space** is the best deal in mode 4: about 18 GB here, nothing is deleted, and `tune2fs -m 5` undoes it.
- **Fallback kernels** is the worst deal in mode 5: under 1 GB, and nothing to boot if the current kernel fails.
- **Linked duplicates** become one file with several names. Fine for music and films. Do not use it on project data:
  editing one changes them all.
- **Proton data** of non-Steam games you added yourself is recognised and never offered.

Removals are logged in `~/.local/state/cleanmaster/history.log`.

## Study: what the good tools do, and what was taken from them

| Source | Idea | Here |
|---|---|---|
| [BleachBit](https://docs.bleachbit.org/doc/frequently-asked-questions.html) | A list of known junk per app; [risky options held back](https://docs.bleachbit.org/doc/expert-mode.html); do not run the GUI as root | Same list approach, three levels, refuses to run as root |
| [Stacer](https://itsfoss.com/ccleaner-alternatives-ubuntu-linux) | Package cache, crash reports, logs and app caches on one page | Clean tab |
| [kondo](https://github.com/tbillington/kondo/) | Finds build folders by project type; describes itself as `rm -rf` with a prompt | Stricter: a folder counts only with proof, such as `package.json` beside `node_modules` |
| [fclones](https://github.com/pkolaczk/fclones) / [yadf benchmarks](https://docs.rs/crate/yadf/1.3.0/source/README.md) | Avoid reading files that cannot match; stay out of the page cache | Size, then both ends, then a full hash. Pages are dropped after reading |
| [uv](https://docs.astral.sh/uv/concepts/cache) | Clean through its own command, which waits for running uv processes | `uv cache clean`, not `rm` |
| [npm](https://docs.npmjs.com/cli/v11/commands/npm-cache) | The cache repairs itself; clearing it is only about space | npm cache is "safe" |
| [apt, journal, flatpak guides](https://itsfoss.com/free-up-space-ubuntu-linux) | `apt clean`, `autoremove`, `journalctl --vacuum-size`, `flatpak uninstall --unused` | Used directly |
| [CPython issue 4489](https://bugs.python.org/issue4489) | Symlink swaps during a recursive delete | Uses `shutil.rmtree`, which guards against this on Linux |

The benchmarks and guides come from their authors; they were not repeated here. The levels are this project's own
judgement.

### What was filling this laptop (22 December 2026)

| | |
|---|---|
| Trash | 23 GB |
| Brave cache | 1.5 GB |
| Crash dumps (espanso, python, satdump, Xorg...) | 1.0 GB |
| uv cache that is not shared with virtualenvs | 757 MB |
| Journal above 200 MB | 696 MB |
| Two old Claude Code versions | 607 MB |
| APT archives | 373 MB |
| Kernel 6.14.0-37 | 385 MB |
| Interrupted initramfs build from 1 December in `/var/tmp` | 342 MB |
| NVIDIA shader cache | 291 MB |

### About this hardware

- Intel draws the desktop and the MX330 runs games and CUDA, so there are two separate shader caches.
- Each kernel has its own NVIDIA module built by DKMS, so old kernels cost more here.
- NVIDIA driver updates can leave old Flatpak GL runtimes behind. "Unused Flatpak runtimes" removes those that are
  not pinned.
- The GPU is not used for duplicate hashing: the work is mostly reading from disk.

## Safety rules

- Nothing outside your home, `/tmp` and `/var/tmp` is deleted directly. System items are fixed commands, run without
  a shell and shown before they run.
- Main folders, keys and password stores, mounted folders and other users' files are always refused.
- Symlinks are removed, never followed.
- Apps with open files are "in use" and skipped. This is checked again just before cleaning.
- The running kernel and the two newest are kept. If apt would remove anything else, the kernel item is not offered.
- apt, flatpak and Docker still ask their own question.

## Left out on purpose

- Cookies, history and passwords: privacy, not storage.
- "Registry" or config cleaning and leftover package configs: little space, real risk.
- Overwriting free space: wears the SSD and frees nothing.
- Dropping the RAM cache: not storage, and slows the PC down.
- Timeshift snapshots: these are backups. Manage them in Timeshift.
- Automatic scheduled cleaning: somebody should look at the list first.

## Stop it coming back

    # limit the journal for good
    sudo mkdir -p /etc/systemd/journald.conf.d
    printf '[Journal]\nSystemMaxUse=200M\n' | sudo tee /etc/systemd/journald.conf.d/size.conf
    sudo systemctl restart systemd-journald
    # limit crash dumps
    sudo mkdir -p /etc/systemd/coredump.conf.d
    printf '[Coredump]\nMaxUse=200M\n' | sudo tee /etc/systemd/coredump.conf.d/size.conf
