"""Run one approved crates.io upload after recording an exclusive attempt.

This tool does not approve a release or decide whether a retry is safe. See
RELEASING.md for the required preflight and the recovery boundary.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import signal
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
        raw = path.read_bytes()
        if raw and not raw.endswith(b"\n"):
            raise ReleaseRefused("attempt ledger ends with an incomplete line")
        events = [json.loads(line) for line in raw.decode("utf-8").splitlines()]
    except ReleaseRefused:
        raise
    except (ValueError, UnicodeError) as error:
        raise ReleaseRefused("attempt ledger is incomplete or invalid") from error
    if not all(isinstance(event, dict) for event in events):
        raise ReleaseRefused("attempt ledger is incomplete or invalid")
    return events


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


def _check_ci_evidence(
    evidence: dict[str, object], candidate: str, package_name: str, package_version: str,
) -> None:
    if (
        evidence.get("repository") != "khiops/async-xpty"
        or evidence.get("workflow") != "CI"
        or evidence.get("conclusion") != "success"
        or evidence.get("event") not in ("push", "workflow_dispatch")
        or evidence.get("candidate_sha") != candidate
        or not isinstance(evidence.get("ref"), str)
        or not evidence["ref"].startswith("refs/heads/")
        or (evidence["event"] == "push" and evidence["ref"] != "refs/heads/main")
    ):
        raise ReleaseRefused("CI run does not identify this main candidate")
    run_id = evidence.get("run_id")
    attempt = evidence.get("attempt")
    if any(type(value) is not int or value < 1 for value in (run_id, attempt)):
        raise ReleaseRefused("CI run identity is incomplete")
    jobs = evidence.get("jobs")
    if not isinstance(jobs, dict) or set(jobs) != {"linux", "macos", "windows"}:
        raise ReleaseRefused("CI evidence needs all three platforms")
    linux_job = jobs["linux"]
    strict = linux_job.get("strict") if isinstance(linux_job, dict) else None
    first_release = (package_name, package_version) == ("async-xpty", "1.0.0")
    if type(strict) is not bool or (not strict and not first_release):
        raise ReleaseRefused("CI strict result is invalid for this package version")
    job_ids: set[int] = set()
    for platform, job in jobs.items():
        if not isinstance(job, dict) or type(job.get("run_id")) is not int or type(job.get("attempt")) is not int or any(
            job.get(key) != value
            for key, value in (
                ("run_id", run_id), ("attempt", attempt), ("checkout_sha", candidate),
                ("conclusion", "success"),
            )
        ) or job.get("strict") is not strict or type(job.get("job_id")) is not int or job["job_id"] < 1:
            raise ReleaseRefused(f"{platform} CI identity or strict result is invalid")
        if job["job_id"] in job_ids:
            raise ReleaseRefused("CI job identifiers must be distinct")
        job_ids.add(job["job_id"])
        covered, total = job.get("covered"), job.get("total")
        if any(type(value) is not int for value in (covered, total)) or total < 1 or covered < 0 or covered > total:
            raise ReleaseRefused(f"{platform} source coverage counts are invalid")
        if strict and covered * 10 < total * 9:
            raise ReleaseRefused(f"{platform} source coverage is below 90%")


def _check_pre_child_history(events: list[dict[str, object]], attempt: int) -> None:
    if len(events) != 2 * (attempt - 1):
        raise ReleaseRefused("attempt ledger does not prove each earlier refusal")
    for previous_attempt in range(1, attempt):
        reserved, rejected = events[2 * (previous_attempt - 1) : 2 * previous_attempt]
        if (
            reserved.get("event") != "reserved"
            or rejected.get("event") != "pre_child_rejected"
            or reserved.get("attempt") != previous_attempt
            or rejected.get("attempt") != previous_attempt
            or not isinstance(reserved.get("approval_id"), str)
            or rejected.get("approval_id") != reserved["approval_id"]
            or not isinstance(reserved.get("dry_run_roots"), list)
            or len(reserved["dry_run_roots"]) != 2
            or not all(isinstance(root, str) for root in reserved["dry_run_roots"])
            or len(set(reserved["dry_run_roots"])) != 2
        ):
            raise ReleaseRefused("attempt ledger does not prove each earlier refusal")


def _is_sha256(value: object, *, allow_uppercase: bool = False) -> bool:
    digits = r"[0-9a-fA-F]{64}" if allow_uppercase else r"[0-9a-f]{64}"
    return isinstance(value, str) and re.fullmatch(digits, value) is not None


def _check_package_receipts(repo: Path, authority: Path, approval: dict[str, object]) -> tuple[str, str]:
    manifest = json.loads((authority / "package-files.json").read_text(encoding="utf-8"))
    if not isinstance(manifest, dict) or (manifest.get("crate"), manifest.get("version")) != (
        approval["crate"], approval["version"]
    ):
        raise ReleaseRefused("package manifest identity is invalid")
    files = manifest.get("files")
    if not isinstance(files, dict) or not {"README.md", "Cargo.lock", ".cargo_vcs_info.json"}.issubset(files):
        raise ReleaseRefused("package manifest is incomplete")
    if not all(isinstance(name, str) and name and _is_sha256(digest) for name, digest in files.items()):
        raise ReleaseRefused("package manifest has invalid file hashes")
    if files["Cargo.lock"] != approval["lock_sha256"]:
        raise ReleaseRefused("package manifest lockfile differs from approval")

    receipts = json.loads((authority / "dry-runs.json").read_text(encoding="utf-8"))
    if not isinstance(receipts, dict):
        raise ReleaseRefused("dry-run receipts are invalid")
    listed = receipts.get("package_list")
    if not isinstance(listed, list) or not all(isinstance(name, str) for name in listed) or len(listed) != len(files) or set(listed) != set(files):
        raise ReleaseRefused("dry-run receipts do not match the package list")
    runs = receipts.get("runs")
    if not isinstance(runs, list) or len(runs) != 2 or not all(isinstance(run, dict) for run in runs):
        raise ReleaseRefused("dry-run receipts need two runs")
    roots: list[str] = []
    for run in runs:
        root = run.get("output_root")
        if not isinstance(root, str) or not Path(root).is_absolute():
            raise ReleaseRefused("dry-run receipts need isolated output roots")
        resolved_root = Path(root).resolve(strict=True)
        if not resolved_root.is_dir() or resolved_root.is_relative_to(repo):
            raise ReleaseRefused("dry-run receipts need isolated output roots")
        roots.append(os.path.normcase(str(resolved_root)))
        if (
            type(run.get("exit_code")) is not int
            or run["exit_code"] != 0
            or run.get("warning") != "aborting upload due to dry run"
            or not _is_sha256(run.get("archive_sha256"), allow_uppercase=True)
            or run.get("manifest_sha256") != approval["manifest_sha256"]
            or run.get("lock_sha256") != approval["lock_sha256"]
            or run.get("vcs_sha") != approval["candidate_sha"]
        ):
            raise ReleaseRefused("dry-run receipts are incomplete or inconsistent")
    if len(set(roots)) != 2:
        raise ReleaseRefused("dry-run receipts reuse an output root")
    consumer = receipts.get("consumer")
    if not isinstance(consumer, dict) or (
        type(consumer.get("exit_code")) is not int
        or consumer["exit_code"] != 0
        or consumer.get("manifest_sha256") != approval["manifest_sha256"]
        or consumer.get("dependency") != f'{approval["crate"]} = "={approval["version"]}"'
    ):
        raise ReleaseRefused("dry-run receipts lack the packaged README consumer result")
    return roots[0], roots[1]


def _check_inputs(repo: Path, authority: Path, approval: dict[str, object]) -> None:
    if authority == repo or authority.is_relative_to(repo):
        raise ReleaseRefused("authority directory must be outside the checkout")
    if approval.get("authority_dir") != str(authority):
        raise ReleaseRefused("approval names another authority directory")
    if approval.get("registry") != "crates-io":
        raise ReleaseRefused("the approved registry must be crates-io")
    if type(approval.get("attempt")) is not int or approval["attempt"] < 1:
        raise ReleaseRefused("approval needs a positive attempt number")
    if not isinstance(approval.get("approval_id"), str) or not approval["approval_id"]:
        raise ReleaseRefused("approval needs an identifier")
    manifest = tomllib.loads((repo / "Cargo.toml").read_text(encoding="utf-8"))
    package = manifest["package"]
    if (package["name"], package["version"]) != (
        approval.get("crate"),
        approval.get("version"),
    ):
        raise ReleaseRefused("Cargo.toml does not match the approval")
    if _git(repo, "rev-parse", "HEAD") != approval.get("candidate_sha"):
        raise ReleaseRefused("checkout SHA differs from the approval")
    try:
        _git(repo, "merge-base", "--is-ancestor", approval["candidate_sha"], "origin/main")
    except subprocess.CalledProcessError as error:
        raise ReleaseRefused("candidate is not an ancestor of fetched origin/main") from error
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
    if sha256(authority / "dry-runs.json") != approval.get("dry_runs_sha256"):
        raise ReleaseRefused("dry-run receipts differ from the approval")
    if sha256(authority / "ci-evidence.json") != approval.get("ci_sha256"):
        raise ReleaseRefused("CI evidence differs from the approval")
    if approval.get("tag") != f"v{package['version']}":
        raise ReleaseRefused("tag differs from the package version")
    if not isinstance(approval.get("account"), str) or not approval["account"]:
        raise ReleaseRefused("approved crates.io account is required")
    preflight = json.loads((authority / "preflight.json").read_text(encoding="utf-8"))
    evidence = json.loads((authority / "ci-evidence.json").read_text(encoding="utf-8"))
    if not isinstance(preflight, dict):
        raise ReleaseRefused("preflight record is invalid")
    if not isinstance(evidence, dict):
        raise ReleaseRefused("CI evidence is invalid")
    _check_ci_evidence(evidence, approval["candidate_sha"], package["name"], package["version"])
    for key in ("candidate_sha", "lock_sha256", "crate", "version", "registry", "tag", "account"):
        if preflight.get(key) != approval.get(key):
            raise ReleaseRefused(f"preflight {key} differs from the approval")
    if preflight.get("manifest_sha256") != approval.get("manifest_sha256"):
        raise ReleaseRefused("package manifest differs from the approval")
    if preflight.get("dry_runs_sha256") != approval.get("dry_runs_sha256"):
        raise ReleaseRefused("dry-run receipts differ from the preflight")
    if preflight.get("ci_sha256") != approval.get("ci_sha256"):
        raise ReleaseRefused("CI evidence differs from the preflight")
    _check_package_receipts(repo, authority, approval)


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
    attempt = approval["attempt"]
    cargo = shutil.which("cargo")
    if cargo is None:
        raise ReleaseRefused("cargo is required")
    sentinel = authority / "admission.json"
    events_path = authority / "attempts.jsonl"
    with _exclusive_lock(authority / "release.lock"):
        _check_inputs(repo, authority, approval)
        roots = _check_package_receipts(repo, authority, approval)
        events = _read_events(events_path)
        if any(event.get("event") == "reserved" and event.get("approval_id") == approval["approval_id"] for event in events):
            raise ReleaseRefused("approval identifier was already used")
        if sentinel.exists():
            try:
                previous = json.loads(sentinel.read_text(encoding="utf-8"))
            except (ValueError, UnicodeError) as error:
                raise ReleaseRefused("admission sentinel is incomplete or invalid") from error
            if previous != {"registry": "crates-io", "crate": approval["crate"], "version": approval["version"]}:
                raise ReleaseRefused("admission sentinel differs from the approval")
            if not events or events[-1].get("event") != "pre_child_rejected":
                raise ReleaseRefused("an earlier attempt may have transmitted; verify only")
            _check_pre_child_history(events, attempt)
            previous_roots = {
                root
                for event in events
                if event.get("event") == "reserved"
                for root in event.get("dry_run_roots", [])
            }
            if any(root in previous_roots for root in roots):
                raise ReleaseRefused("a fresh preflight and output roots are required")
            previous_approval = events[-2].get("approval")
            if not isinstance(previous_approval, dict) or (
                previous_approval.get("dry_runs_sha256") == approval["dry_runs_sha256"]
                or previous_approval.get("preflight_sha256") == approval["preflight_sha256"]
            ):
                raise ReleaseRefused("a fresh preflight and approval are required")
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
            {
                "event": "reserved",
                "attempt": attempt,
                "approval_id": approval["approval_id"],
                "dry_run_roots": list(roots),
                "approval": {
                    key: approval[key]
                    for key in (
                        "candidate_sha", "crate", "version", "registry", "tag", "account",
                        "lock_sha256", "manifest_sha256", "dry_runs_sha256", "ci_sha256",
                        "notes_sha256", "preflight_sha256",
                    )
                },
            },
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
            "--config",
            'registries.crates-io.protocol="sparse"',
            "--config",
            "net.git-fetch-with-cli=false",
            "--config",
            f"resolver.lockfile-path={json.dumps((repo / 'Cargo.lock').as_posix(), ensure_ascii=False)}",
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
            previous_handler = signal.getsignal(signal.SIGINT)
            def defer_interrupt(_signum: int, _frame: object) -> None:
                # The admission is already irreversible; finish waiting under the lock.
                pass
            signal.signal(signal.SIGINT, defer_interrupt)
            try:
                child = subprocess.Popen(command, cwd=repo, env=env)
                while True:
                    try:
                        exit_code = child.wait()
                        break
                    except KeyboardInterrupt:
                        continue
            finally:
                signal.signal(signal.SIGINT, previous_handler)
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
    parser.add_argument("--check-only", action="store_true", help="validate approved preflight without a token or upload")
    args = parser.parse_args()
    try:
        approval = json.loads((args.authority / "approval.json").read_text(encoding="utf-8"))
        if not isinstance(approval, dict):
            raise ReleaseRefused("approval record is invalid")
        if args.check_only:
            _check_inputs(args.checkout.resolve(strict=True), args.authority.resolve(strict=True), approval)
            print("Approved preflight is valid; no upload attempted")
            return 0
        return publish_once(args.checkout, args.authority, approval)
    except (ReleaseRefused, OSError, subprocess.CalledProcessError, ValueError, KeyError) as error:
        print(f"Upload not started or result unverified: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
