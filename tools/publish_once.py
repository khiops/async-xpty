"""Run one approved crates.io upload after recording an exclusive attempt.

This tool does not approve a release or decide whether a retry is safe. See
RELEASING.md for the required preflight and the recovery boundary.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tomllib
from contextlib import contextmanager
from pathlib import Path
from typing import Callable, Iterator


class ReleaseRefused(Exception):
    """The upload must not start."""


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _fsync_directory(path: Path) -> None:
    if os.name != "nt":
        fd = os.open(path, os.O_RDONLY)
        try:
            os.fsync(fd)
        finally:
            os.close(fd)


@contextmanager
def _exclusive_lock(path: Path) -> Iterator[None]:
    with path.open("a+b") as lock:
        lock.seek(0, os.SEEK_END)
        if lock.tell() == 0:
            lock.write(b"0")
            lock.flush()
            os.fsync(lock.fileno())
        lock.seek(0)
        if os.name == "nt":
            import msvcrt

            try:
                msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
            except OSError as error:
                raise ReleaseRefused("another release runner holds the lock") from error
            try:
                yield
            finally:
                lock.seek(0)
                msvcrt.locking(lock.fileno(), msvcrt.LK_UNLCK, 1)
        else:
            import fcntl

            try:
                fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as error:
                raise ReleaseRefused("another release runner holds the lock") from error
            try:
                yield
            finally:
                fcntl.flock(lock.fileno(), fcntl.LOCK_UN)


def _append_event(path: Path, event: dict[str, object]) -> None:
    with path.open("ab") as events:
        events.write((json.dumps(event, sort_keys=True) + "\n").encode("utf-8"))
        events.flush()
        os.fsync(events.fileno())


def _read_events(path: Path) -> list[dict[str, object]]:
    if not path.exists():
        return []
    try:
        return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
    except (ValueError, UnicodeError) as error:
        raise ReleaseRefused("attempt ledger is incomplete or invalid") from error


def _git(repo: Path, *args: str) -> str:
    # No credential should reach Git or any helper it might invoke.
    env = os.environ.copy()
    env.pop("CARGO_REGISTRY_TOKEN", None)
    result = subprocess.run(
        ["git", "--no-optional-locks", *args],
        cwd=repo,
        env=env,
        check=True,
        capture_output=True,
        text=True,
    )
    return result.stdout.strip()


def _check_inputs(repo: Path, authority: Path, approval: dict[str, object]) -> None:
    if authority == repo or authority.is_relative_to(repo):
        raise ReleaseRefused("authority directory must be outside the checkout")
    if approval.get("authority_dir") != str(authority):
        raise ReleaseRefused("approval names another authority directory")
    if approval.get("registry") != "crates-io":
        raise ReleaseRefused("the approved registry must be crates-io")
    manifest = tomllib.loads((repo / "Cargo.toml").read_text(encoding="utf-8"))
    package = manifest["package"]
    if (package["name"], package["version"]) != (
        approval.get("crate"),
        approval.get("version"),
    ):
        raise ReleaseRefused("Cargo.toml does not match the approval")
    if _git(repo, "rev-parse", "HEAD") != approval.get("candidate_sha"):
        raise ReleaseRefused("checkout SHA differs from the approval")
    if _git(repo, "status", "--porcelain", "--untracked-files=normal"):
        raise ReleaseRefused("checkout is dirty")
    if sha256(repo / "Cargo.lock") != approval.get("lock_sha256"):
        raise ReleaseRefused("Cargo.lock differs from the approval")
    if sha256(authority / "preflight.json") != approval.get("preflight_sha256"):
        raise ReleaseRefused("preflight record differs from the approval")
    if sha256(authority / "package-files.json") != approval.get("manifest_sha256"):
        raise ReleaseRefused("package manifest differs from the approval")
    if sha256(authority / "release-notes.md") != approval.get("notes_sha256"):
        raise ReleaseRefused("release notes differ from the approval")
    preflight = json.loads((authority / "preflight.json").read_text(encoding="utf-8"))
    for key in ("candidate_sha", "lock_sha256", "crate", "version", "registry"):
        if preflight.get(key) != approval.get(key):
            raise ReleaseRefused(f"preflight {key} differs from the approval")
    if preflight.get("manifest_sha256") != approval.get("manifest_sha256"):
        raise ReleaseRefused("package manifest differs from the approval")


def publish_once(
    repo: Path,
    authority: Path,
    approval: dict[str, object],
    *,
    launch: Callable[[list[str], Path, dict[str, str]], int] | None = None,
) -> int:
    """Reserve one attempt, then run Cargo; uncertainty never clears the reservation."""
    repo = repo.resolve(strict=True)
    authority = authority.resolve(strict=True)
    if not os.environ.get("CARGO_REGISTRY_TOKEN"):
        raise ReleaseRefused("CARGO_REGISTRY_TOKEN is required for the upload")
    _check_inputs(repo, authority, approval)
    attempt = approval.get("attempt")
    if not isinstance(attempt, int) or attempt < 1:
        raise ReleaseRefused("approval needs a positive attempt number")
    if not isinstance(approval.get("approval_id"), str) or not approval["approval_id"]:
        raise ReleaseRefused("approval needs an identifier")
    cargo = shutil.which("cargo")
    if cargo is None:
        raise ReleaseRefused("cargo is required")
    sentinel = authority / "admission.json"
    events_path = authority / "attempts.jsonl"
    with _exclusive_lock(authority / "release.lock"):
        _check_inputs(repo, authority, approval)
        events = _read_events(events_path)
        if sentinel.exists():
            if not events or events[-1].get("event") != "pre_child_rejected":
                raise ReleaseRefused("an earlier attempt may have transmitted; verify only")
            if events[-1].get("attempt") != attempt - 1:
                raise ReleaseRefused("a fresh sequential approval is required")
            if events[-1].get("approval_id") == approval["approval_id"]:
                raise ReleaseRefused("a new approval is required for another attempt")
        else:
            if events or attempt != 1:
                raise ReleaseRefused("admission state is incomplete")
            fd = os.open(sentinel, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            try:
                with os.fdopen(fd, "wb") as record:
                    record.write(
                        json.dumps(
                            {"registry": "crates-io", "crate": approval["crate"], "version": approval["version"]},
                            sort_keys=True,
                        ).encode("utf-8")
                    )
                    record.flush()
                    os.fsync(record.fileno())
            finally:
                _fsync_directory(authority)
        _append_event(
            events_path,
            {"event": "reserved", "attempt": attempt, "approval_id": approval["approval_id"]},
        )
        try:
            _check_inputs(repo, authority, approval)
            if not Path(cargo).is_file():
                raise ReleaseRefused("cargo executable disappeared before launch")
        except Exception as error:
            _append_event(
                events_path,
                {"event": "pre_child_rejected", "attempt": attempt, "approval_id": approval["approval_id"]},
            )
            raise ReleaseRefused(f"pre-launch validation failed: {error}") from error
        command = [
            cargo,
            "--config",
            'registry.credential-provider="cargo:token"',
            "publish",
            "--no-verify",
            "--locked",
            "--registry",
            "crates-io",
        ]
        env = os.environ.copy()
        # The reservation is already durable. Any launch exception is ambiguous.
        _append_event(
            events_path,
            {"event": "launching", "attempt": attempt, "approval_id": approval["approval_id"]},
        )
        if launch is None:
            child = subprocess.Popen(command, cwd=repo, env=env)
            exit_code = child.wait()
        else:
            exit_code = launch(command, repo, env)
        _append_event(
            events_path,
            {"event": "finished", "attempt": attempt, "approval_id": approval["approval_id"], "exit_code": exit_code},
        )
        return exit_code


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--checkout", required=True, type=Path)
    parser.add_argument("--authority", required=True, type=Path)
    args = parser.parse_args()
    try:
        approval = json.loads((args.authority / "approval.json").read_text(encoding="utf-8"))
        return publish_once(args.checkout, args.authority, approval)
    except (ReleaseRefused, OSError, subprocess.CalledProcessError, ValueError, KeyError) as error:
        print(f"Upload not started or result unverified: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
