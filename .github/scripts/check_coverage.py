"""Validate and report source-line coverage for one CI platform."""

import argparse
import json
import sys
from pathlib import Path


def fail(message: str) -> None:
    raise ValueError(message)


def source_name(filename: str, root: Path) -> str:
    try:
        return Path(filename).resolve().relative_to(root).as_posix()
    except ValueError:
        fail(f"source path is outside checkout: {filename}")


def line_count(entry: dict) -> tuple[int, int]:
    lines = entry["summary"]["lines"]
    covered, count = lines["covered"], lines["count"]
    if (type(covered) is not int or type(count) is not int or count <= 0
            or covered < 0 or covered > count):
        fail("invalid source-line counters")
    return covered, count


def inspect(report: Path, root: Path, profiles: Path, platform: str) -> tuple[int, int]:
    if not profiles.is_dir() or not any(
        path.is_file() and path.stat().st_size > 0
        for path in profiles.rglob("*.profraw")
    ):
        fail("no nonempty raw coverage profile in the fresh target")
    try:
        payload = json.loads(report.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError) as error:
        fail(f"missing or invalid coverage report: {error}")
    datasets = payload.get("data")
    if not isinstance(datasets, list) or len(datasets) != 1:
        fail("coverage report must contain one data set")
    data = datasets[0]
    files = data.get("files")
    if not isinstance(files, list):
        fail("coverage report has no file list")
    expected = {"src/command.rs", "src/lib.rs", f"src/{'windows' if platform == 'windows' else 'unix'}.rs"}
    observed: dict[str, tuple[int, int]] = {}
    for entry in files:
        name = source_name(entry["filename"], root)
        if name in observed:
            fail(f"duplicate source file: {name}")
        observed[name] = line_count(entry)
    if observed.keys() != expected:
        fail(f"unexpected source inventory: expected {sorted(expected)}, got {sorted(observed)}")
    if platform != "windows":
        child = [function for function in data.get("functions", [])
                 if "child_setup" in function.get("name", "")
                 and any(source_name(name, root) == "src/unix.rs"
                         for name in function.get("filenames", []))]
        if not child or not any(type(item.get("count")) is int and item["count"] > 0
                                for item in child):
            fail("post-fork child_setup counter is zero or missing")

    total_covered = total_count = 0
    for name in sorted(observed):
        covered, count = observed[name]
        total_covered += covered
        total_count += count
        print(f"{platform} {name}: {covered}/{count} ({covered / count:.2%})", flush=True)
    print(f"{platform} total: {total_covered}/{total_count} "
          f"({total_covered / total_count:.2%})", flush=True)
    return total_covered, total_count


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", type=str.lower,
                        choices=("linux", "macos", "windows"), required=True)
    parser.add_argument("--report", type=Path, required=True)
    parser.add_argument("--repo-root", type=Path, required=True)
    parser.add_argument("--profiles", type=Path, required=True)
    parser.add_argument("--strict", action="store_true")
    args = parser.parse_args()
    try:
        covered, count = inspect(args.report, args.repo_root.resolve(), args.profiles,
                                 args.platform)
    except (ValueError, KeyError, TypeError, AttributeError) as error:
        print(f"invalid coverage result: {error}", file=sys.stderr)
        return 2
    if args.strict and covered * 10 < count * 9:
        print(f"{args.platform} source coverage is below 90%", file=sys.stderr)
        return 1
    if not args.strict:
        print("informational coverage only; 90% is not yet enforced", flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
