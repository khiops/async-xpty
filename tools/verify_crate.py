"""Inventory or verify a .crate archive without extracting archive paths."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import tarfile
from pathlib import Path


class InvalidCrate(Exception):
    """The archive cannot be used as release evidence."""


def archive_files(archive: Path, crate: str, version: str) -> dict[str, str]:
    prefix = f"{crate}-{version}/"
    files: dict[str, str] = {}
    seen: set[str] = set()
    total = 0
    try:
        with tarfile.open(archive, "r:gz") as package:
            for entry in package:
                name = entry.name
                if not name.startswith(prefix):
                    raise InvalidCrate(f"unexpected archive path: {name}")
                relative = name[len(prefix) :].rstrip("/")
                parts = relative.split("/")
                if not relative or any(part in ("", ".", "..") for part in parts) or "\\" in relative:
                    raise InvalidCrate(f"unsafe archive path: {name}")
                key = relative.casefold()
                if key in seen:
                    raise InvalidCrate(f"duplicate archive path: {name}")
                seen.add(key)
                if entry.isdir():
                    continue
                if not entry.isfile():
                    raise InvalidCrate(f"unsupported archive entry: {name}")
                total += entry.size
                if total > 100 * 1024 * 1024:
                    raise InvalidCrate("uncompressed archive exceeds 100 MiB")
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
    except (OSError, EOFError, tarfile.TarError) as error:
        raise InvalidCrate(f"cannot read complete archive: {error}") from error
    if not files:
        raise InvalidCrate("archive has no files")
    return dict(sorted(files.items()))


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
        files = archive_files(args.archive, args.crate, args.version)
        record = {"crate": args.crate, "version": args.version, "files": files}
        if args.mode == "manifest":
            if args.manifest.exists():
                raise InvalidCrate("manifest already exists")
            args.manifest.write_text(json.dumps(record, sort_keys=True, indent=2) + "\n", encoding="utf-8")
        else:
            if args.checksum is None or re.fullmatch(r"[0-9a-fA-F]{64}", args.checksum) is None:
                raise InvalidCrate("registry checksum is required")
            with args.archive.open("rb") as source:
                digest = hashlib.file_digest(source, "sha256").hexdigest()
            if digest != args.checksum.lower():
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
