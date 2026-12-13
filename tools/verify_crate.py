"""Inventory or verify a .crate archive without extracting archive paths."""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import re
import tarfile
import zlib
from pathlib import Path


class InvalidCrate(Exception):
    """The archive cannot be used as release evidence."""


_WINDOWS_DEVICES = {
    "CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$",
    *(f"COM{number}" for number in "123456789¹²³"),
    *(f"LPT{number}" for number in "123456789¹²³"),
}


def _unsafe_windows_part(part: str) -> bool:
    base = part.split(".", 1)[0].rstrip(" ").upper()
    return (
        part in ("", ".", "..")
        or part[-1] in (" ", ".")
        or any(char in part for char in '<>:"|?*')
        or any(ord(char) < 32 for char in part)
        or base in _WINDOWS_DEVICES
    )


def archive_files(archive: Path, crate: str, version: str) -> tuple[dict[str, str], str]:
    if archive.stat().st_size > 50 * 1024 * 1024:
        raise InvalidCrate("compressed archive exceeds 50 MiB")
    compressed = archive.read_bytes()
    if len(compressed) > 50 * 1024 * 1024:
        raise InvalidCrate("compressed archive exceeds 50 MiB")
    checksum = hashlib.sha256(compressed).hexdigest()
    try:
        decoder = zlib.decompressobj(31)
        content = decoder.decompress(compressed, 100 * 1024 * 1024 + 1)
        if len(content) > 100 * 1024 * 1024 or decoder.unconsumed_tail:
            raise InvalidCrate("uncompressed archive exceeds 100 MiB")
        content += decoder.flush(100 * 1024 * 1024 + 1 - len(content))
    except zlib.error as error:
        raise InvalidCrate(f"incomplete gzip stream: {error}") from error
    if not decoder.eof or decoder.unused_data or decoder.unconsumed_tail:
        raise InvalidCrate("incomplete or trailing gzip stream")
    if len(content) > 100 * 1024 * 1024:
        raise InvalidCrate("uncompressed archive exceeds 100 MiB")
    prefix = f"{crate}-{version}/"
    files: dict[str, str] = {}
    kinds: dict[str, tuple[str, str]] = {}
    explicit_directories: set[str] = set()
    root_seen = False
    try:
        with tarfile.open(fileobj=io.BytesIO(content), mode="r:") as package:
            for entry in package:
                name = entry.name
                if entry.isdir() and name.rstrip("/") == prefix.rstrip("/"):
                    if root_seen:
                        raise InvalidCrate("duplicate archive root directory")
                    root_seen = True
                    continue
                if not name.startswith(prefix):
                    raise InvalidCrate(f"unexpected archive path: {name}")
                if entry.isfile() and name.endswith("/"):
                    raise InvalidCrate(f"unsafe archive path: {name}")
                relative = name[len(prefix) :].rstrip("/")
                parts = relative.split("/")
                if not relative or "\\" in relative or any(_unsafe_windows_part(part) for part in parts):
                    raise InvalidCrate(f"unsafe archive path: {name}")
                for depth in range(1, len(parts)):
                    parent_name = "/".join(parts[:depth])
                    parent = parent_name.casefold()
                    prior = kinds.get(parent)
                    if prior is not None and prior[0] == "file":
                        raise InvalidCrate(f"file is also a directory: {name}")
                    if prior is not None and prior[1] != parent_name:
                        raise InvalidCrate(f"conflicting directory spelling: {name}")
                    kinds[parent] = ("directory", parent_name)
                key = relative.casefold()
                prior = kinds.get(key)
                if entry.isdir():
                    if prior is not None and prior[0] == "file":
                        raise InvalidCrate(f"file is also a directory: {name}")
                    if prior is not None and prior[1] != relative:
                        raise InvalidCrate(f"conflicting directory spelling: {name}")
                    if key in explicit_directories:
                        raise InvalidCrate(f"duplicate archive path: {name}")
                    kinds[key] = ("directory", relative)
                    explicit_directories.add(key)
                    continue
                if not entry.isfile():
                    raise InvalidCrate(f"unsupported archive entry: {name}")
                if prior is not None and prior[0] == "directory":
                    raise InvalidCrate(f"directory is also a file: {name}")
                if prior is not None and prior[0] == "file":
                    raise InvalidCrate(f"duplicate archive path: {name}")
                kinds[key] = ("file", relative)
                source = package.extractfile(entry)
                if source is None:
                    raise InvalidCrate(f"missing archive content: {name}")
                digest = hashlib.sha256()
                count = 0
                with source:
                    for chunk in iter(lambda: source.read(1024 * 1024), b""):
                        count += len(chunk)
                        digest.update(chunk)
                if count != entry.size:
                    raise InvalidCrate(f"incomplete archive content: {name}")
                files[relative] = digest.hexdigest()
            trailer = content[package.offset :]
            if len(trailer) < 1024 or len(trailer) % 512 or any(trailer):
                raise InvalidCrate("incomplete or nonzero TAR trailer")
    except (OSError, EOFError, tarfile.TarError) as error:
        raise InvalidCrate(f"cannot read complete archive: {error}") from error
    if not files:
        raise InvalidCrate("archive has no files")
    return dict(sorted(files.items())), checksum


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("manifest", "verify"))
    parser.add_argument("--archive", required=True, type=Path)
    parser.add_argument("--crate", required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--manifest", required=True, type=Path)
    parser.add_argument("--checksum")
    args = parser.parse_args()
    try:
        files, checksum = archive_files(args.archive, args.crate, args.version)
        record = {"crate": args.crate, "version": args.version, "files": files}
        if args.mode == "manifest":
            if args.manifest.exists():
                raise InvalidCrate("manifest already exists")
            args.manifest.write_text(json.dumps(record, sort_keys=True, indent=2) + "\n", encoding="utf-8")
        else:
            if args.checksum is None or re.fullmatch(r"[0-9a-fA-F]{64}", args.checksum) is None:
                raise InvalidCrate("registry checksum is required")
            if checksum != args.checksum.lower():
                raise InvalidCrate("registry checksum differs from downloaded archive")
            expected = json.loads(args.manifest.read_text(encoding="utf-8"))
            if record != expected:
                raise InvalidCrate("archive files differ from approved manifest")
        print(f"Verified {len(files)} files in {args.archive.name}")
        return 0
    except (InvalidCrate, OSError, ValueError) as error:
        parser.exit(1, f"Unverified crate: {error}\n")


if __name__ == "__main__":
    raise SystemExit(main())
