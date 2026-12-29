"""WizTree-style nested treemap for a character grid. Pure layout: no curses in here."""
import os
from collections import namedtuple

Tile = namedtuple("Tile", "path name size x y w h depth kind owner")   # owner: the top-level entry it belongs to
KINDS = ("folder", "video", "audio", "image", "archive", "code", "program", "document", "other")
EXT = {e: k for k, exts in {
    "video": "mp4 mkv avi mov webm m4v wmv flv ts",
    "audio": "mp3 flac wav ogg opus m4a aac wma",
    "image": "jpg jpeg png gif webp bmp tif tiff heic svg raw cr2 nef psd xcf",
    "archive": "zip gz xz zst bz2 7z rar tar tgz deb rpm iso img pack bin vz jar whl",
    "code": "py js ts c cpp h rs go java html css json xml ipynb sqlite db csv npy npz h5 hdf5 parquet",
    "program": "so exe dll appimage a o pyd node pak vpk ucas pck wasm",
    "document": "pdf doc docx xls xlsx ppt pptx odt ods epub mobi txt md log"}.items() for e in exts.split()}
MOST = 60   # entries drawn per folder; the rest share one tile


def kind(name):
    parts = name.lower().split(".")
    return "program" if "so" in parts[1:] else EXT.get(parts[-1], "other") if len(parts) > 1 else "other"


def squarify(sizes, x, y, w, h):
    """Rectangles with areas proportional to `sizes` (largest first), kept as square as possible."""
    out, total, n = [], sum(sizes), 0
    while n < len(sizes) and w > 0 and h > 0 and total > 0:
        side, scale = min(w, h), w * h / total
        row, best = [], float("inf")
        while n + len(row) < len(sizes):
            trial = row + [sizes[n + len(row)] * scale]
            s = sum(trial)
            worst = max(max(side * side * a / (s * s), s * s / (side * side * a)) for a in trial if a > 0) if s else 0
            if row and worst > best:
                break
            row, best = trial, worst
        s = sum(row)
        thick, at = s / side, 0
        for a in row:
            length = a / thick if thick else 0
            out.append((x, y + at, thick, length) if w >= h else (x + at, y, length, thick))
            at += length
        if w >= h:
            x, w = x + thick, w - thick
        else:
            y, h = y + thick, h - thick
        total -= s / scale
        n += len(row)
    return out


class Map:
    def __init__(self, tree):
        self.tree = tree
        self.files, self.kinds = {}, {}
        for size, path, *_ in tree.big:
            d, k = os.path.dirname(path), kind(os.path.basename(path))
            self.files.setdefault(d, []).append((path, size))
            while d in tree.size:   # what each folder above it mostly holds
                mix = self.kinds.setdefault(d, {})
                mix[k] = mix.get(k, 0) + size
                if d == tree.root:
                    break
                d = os.path.dirname(d)

    def mostly(self, d):
        mix = self.kinds.get(d)
        return max(mix, key=mix.get) if mix else "folder"

    def children(self, d):
        """[(path, size, is_dir)], largest first, and the bytes in files too small to list."""
        size = self.tree.size
        kids = [(p, size.get(p, 0), True) for p in self.tree.kids.get(d, ())]
        kids += [(p, s, False) for p, s in self.files.get(d, ())]
        kids.sort(key=lambda k: -k[1])
        return kids, max(0, size.get(d, 0) - sum(k[1] for k in kids))

    def layout(self, d, x, y, w, h, depth=0, owner=None):
        kids, rest = self.children(d)
        rest += sum(k[1] for k in kids[MOST:])
        mix = {}
        for p, s, isdir in kids[MOST:]:
            k = self.mostly(p) if isdir else kind(os.path.basename(p))
            mix[k] = mix.get(k, 0) + s
        rest_kind = max(mix, key=mix.get) if mix else "other"
        kids = [k for k in kids[:MOST] if k[1] > 0]
        entries = sorted([*kids, *([(None, rest, False)] if rest else [])], key=lambda k: -k[1])
        tiles = []
        # a character is about twice as tall as wide, so lay out with doubled height
        for (path, size, isdir), (rx, ry, rw, rh) in zip(entries, squarify([e[1] for e in entries], x, y * 2, w, h * 2)):
            x0, x1, y0, y1 = round(rx), round(rx + rw), round(ry / 2), round((ry + rh) / 2)
            if x1 <= x0 or y1 <= y0:
                continue
            mine = owner if depth else path
            name = os.path.basename(path) + "/" * isdir if path else "smaller files"
            opens = isdir and x1 - x0 >= 9 and y1 - y0 >= 3   # a folder too small to open takes its contents' colour
            tiles.append(Tile(path, name, size, x0, y0, x1 - x0, y1 - y0, depth,
                              "folder" if opens else self.mostly(path) if isdir else kind(name) if path else rest_kind, mine))
            if opens:
                tiles += self.layout(path, x0 + 1, y0 + 1, x1 - x0 - 1, y1 - y0 - 1, depth + 1, mine)
        return tiles


def neighbour(tiles, path, dx, dy):
    """The top-level tile reached by moving from `path` in a direction."""
    tops = [t for t in tiles if t.depth == 0 and t.path]
    here = next((t for t in tops if t.path == path), None)
    if not here:
        return tops[0].path if tops else None
    mid = lambda t: (t.x + t.w / 2, (t.y + t.h / 2) * 2)
    cx, cy = mid(here)

    def cost(t):
        # distance to the facing edge, then how far off-line it is
        ahead = ((t.x - here.x - here.w) if dx > 0 else (here.x - t.x - t.w)) if dx else \
                2 * ((t.y - here.y - here.h) if dy > 0 else (here.y - t.y - t.h))
        lo, hi, at = (t.y * 2, (t.y + t.h) * 2, cy) if dx else (t.x, t.x + t.w, cx)
        return (max(0, lo - at, at - hi) * 3 + ahead, abs(mid(t)[1] - cy) + abs(mid(t)[0] - cx)) if ahead >= 0 else None
    options = [(c, t.path) for t in tops if t is not here and (c := cost(t)) is not None]
    return min(options)[1] if options else path
