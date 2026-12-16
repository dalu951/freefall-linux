"""Fetch only some screenshots of AgentNet's split image archive.

AgentNet's Ubuntu screenshots are one zip split into 14 parts (73.5 GB). This
reads the archive's central directory from the last part with HTTP range
requests, then downloads just the named images byte range by byte range, so a
sample of a few hundred screenshots costs a few hundred MB, not the archive.

    python scripts/agentnet_sample_images.py names.txt OUT_DIR [--split ubuntu_images]

`names.txt`: one image file name per line (as in the trajectories' "image").
"""

from __future__ import annotations

import argparse
import struct
import sys
import urllib.request
import zlib
from pathlib import Path

BASE = "https://huggingface.co/datasets/xlangai/AgentNet/resolve/main"


def fetch(url: str, start: int, end: int) -> bytes:
    """Bytes start..end (inclusive) of url."""
    req = urllib.request.Request(url, headers={"Range": f"bytes={start}-{end}", "User-Agent": "freefall-dataset"})
    with urllib.request.urlopen(req, timeout=120) as r:
        return r.read()


def size_of(url: str) -> int:
    req = urllib.request.Request(url, method="HEAD", headers={"User-Agent": "freefall-dataset"})
    with urllib.request.urlopen(req, timeout=60) as r:
        return int(r.headers["Content-Length"])


class SplitZip:
    def __init__(self, split: str):
        self.split = split
        self.last = f"{BASE}/{split}/images.zip"
        self.last_size = size_of(self.last)
        self.part_size: int | None = None

    def directory(self) -> dict[str, tuple[int, int, int, int]]:
        """name -> (disk, local header offset, compressed size, method)."""
        tail = fetch(self.last, self.last_size - 65_557, self.last_size - 1)
        eocd = tail.rfind(b"PK\x05\x06")
        if eocd < 0:
            raise RuntimeError("no end of central directory")
        (disk_n, _cd_disk, _n_here, n_total, cd_size, cd_off, _c) = struct.unpack(
            "<HHHHIIH", tail[eocd + 4 : eocd + 22]
        )
        disks = disk_n + 1
        cd_disk = _cd_disk
        if 0xFFFFFFFF in (cd_size, cd_off) or n_total == 0xFFFF or cd_disk == 0xFFFF:
            loc = tail.rfind(b"PK\x06\x07")
            (z64_disk, z64_off, total_disks) = struct.unpack("<IQI", tail[loc + 4 : loc + 20])
            disks = total_disks
            z = fetch(self.part_url(z64_disk, disks), z64_off, z64_off + 55)
            (n_total, cd_size, cd_off) = struct.unpack("<QQQ", z[32:56])
            cd_disk = struct.unpack("<I", z[20:24])[0]
        self.disks = disks
        cd = fetch(self.part_url(cd_disk, disks), cd_off, cd_off + cd_size - 1)
        out = {}
        i = 0
        while i + 46 <= len(cd) and cd[i : i + 4] == b"PK\x01\x02":
            method = struct.unpack("<H", cd[i + 10 : i + 12])[0]
            csize, _usize = struct.unpack("<II", cd[i + 20 : i + 28])
            nlen, elen, clen, disk = struct.unpack("<HHHH", cd[i + 28 : i + 36])
            off = struct.unpack("<I", cd[i + 42 : i + 46])[0]
            name = cd[i + 46 : i + 46 + nlen].decode("utf-8", "replace")
            extra = cd[i + 46 + nlen : i + 46 + nlen + elen]
            j = 0
            while j + 4 <= len(extra):  # ZIP64 extra: the fields that are 0xFFFF.. in order
                hid, hlen = struct.unpack("<HH", extra[j : j + 4])
                if hid == 1:
                    vals = list(struct.unpack(f"<{hlen // 8}Q", extra[j + 4 : j + 4 + (hlen // 8) * 8]))
                    if _usize == 0xFFFFFFFF:
                        vals.pop(0)
                    if csize == 0xFFFFFFFF:
                        csize = vals.pop(0)
                    if off == 0xFFFFFFFF:
                        off = vals.pop(0)
                j += 4 + hlen
            out[Path(name).name] = (disk, off, csize, method)
            i += 46 + nlen + elen + clen
        return out

    def part_url(self, disk: int, disks: int) -> str:
        return self.last if disk == disks - 1 else f"{BASE}/{self.split}/images.z{disk + 1:02d}"

    def read(self, disk: int, off: int, n: int) -> bytes:
        """n bytes from (disk, off), continuing into the next part."""
        if self.part_size is None:
            self.part_size = size_of(self.part_url(0, self.disks))
        out = b""
        while n > 0:
            size = self.last_size if disk == self.disks - 1 else self.part_size
            take = min(n, size - off)
            out += fetch(self.part_url(disk, self.disks), off, off + take - 1)
            n -= take
            disk, off = disk + 1, 0
        return out

    def extract(self, entry) -> bytes:
        disk, off, csize, method = entry
        head = self.read(disk, off, 30)
        if head[:4] != b"PK\x03\x04":
            raise RuntimeError("bad local header")
        nlen, elen = struct.unpack("<HH", head[26:30])
        start = off + 30 + nlen + elen
        # The data may start in the next part when the header ends this one.
        size = self.last_size if disk == self.disks - 1 else self.part_size
        if start >= size:
            disk, start = disk + 1, start - size
        data = self.read(disk, start, csize)
        if method == 0:
            return data
        if method == 8:
            return zlib.decompress(data, -15)
        raise RuntimeError(f"unsupported compression {method}")


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("names")
    ap.add_argument("out")
    ap.add_argument("--split", default="ubuntu_images")
    a = ap.parse_args()
    out = Path(a.out)
    out.mkdir(parents=True, exist_ok=True)
    z = SplitZip(a.split)
    entries = z.directory()
    print(f"{len(entries)} files in the archive", file=sys.stderr)
    got = 0
    for name in Path(a.names).read_text().split():
        dst = out / name
        if dst.exists() or name not in entries:
            continue
        dst.write_bytes(z.extract(entries[name]))
        got += 1
    print(f"{got} images -> {out}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
