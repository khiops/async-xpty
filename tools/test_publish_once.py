"""Behavior checks for the one-shot release entry point, without an upload."""

from __future__ import annotations

import gzip
import io
import json
import multiprocessing
import os
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

from tools import publish_once as publisher
from tools import verify_crate


SHA = "a" * 40


def _worker(
    checkout: str,
    authority: str,
    approval: dict[str, object],
    start: multiprocessing.synchronize.Event,
    release: multiprocessing.synchronize.Event,
    results: multiprocessing.Queue,
) -> None:
    os.environ["CARGO_REGISTRY_TOKEN"] = "test-token"
    with mock.patch.object(publisher, "_git", side_effect=lambda _repo, *args: SHA if args[0] == "rev-parse" else ""), mock.patch.object(
        publisher.shutil, "which", return_value=sys.executable
    ):
        start.wait(10)

        def fake_cargo(_command: list[str], _repo: Path, _env: dict[str, str]) -> int:
            events = publisher._read_events(Path(authority) / "attempts.jsonl")
            if [event["event"] for event in events] != ["reserved", "launching"]:
                raise AssertionError("the durable reservation must precede Cargo")
            if not (Path(authority) / "admission.json").is_file():
                raise AssertionError("the admission sentinel must precede Cargo")
            (Path(authority) / f"launched-{os.getpid()}").write_text("1", encoding="ascii")
            release.wait(10)
            return 0

        try:
            result = publisher.publish_once(
                Path(checkout), Path(authority), approval, launch=fake_cargo
            )
            results.put(("completed", result))
        except publisher.ReleaseRefused as error:
            results.put(("refused", str(error)))


class PublishOnceTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        root = Path(self.temporary.name)
        self.checkout = root / "checkout"
        self.authority = root / "authority"
        self.checkout.mkdir()
        self.authority.mkdir()
        (self.checkout / "Cargo.toml").write_text(
            '[package]\nname = "async-xpty"\nversion = "0.1.0"\n', encoding="utf-8"
        )
        (self.checkout / "Cargo.lock").write_text("locked dependencies\n", encoding="utf-8")
        (self.authority / "release-notes.md").write_text("Release notes\n", encoding="utf-8")
        (self.authority / "package-files.json").write_text('{"files":[]}', encoding="utf-8")
        (self.authority / "dry-runs.json").write_text('{"runs":[]}', encoding="utf-8")
        evidence = {
            "repository": "khiops/async-xpty",
            "ref": "refs/heads/main",
            "event": "push",
            "candidate_sha": SHA,
            "run_id": 42,
            "attempt": 1,
            "jobs": {
                platform: {
                    "run_id": 42,
                    "attempt": 1,
                    "job_id": job_id,
                    "checkout_sha": SHA,
                    "strict": True,
                    "conclusion": "success",
                    "covered": 90,
                    "total": 100,
                }
                for job_id, platform in enumerate(("linux", "macos", "windows"), start=1)
            },
        }
        (self.authority / "ci-evidence.json").write_text(json.dumps(evidence), encoding="utf-8")
        self.approval: dict[str, object] = {
            "authority_dir": str(self.authority.resolve()),
            "registry": "crates-io",
            "crate": "async-xpty",
            "version": "0.1.0",
            "tag": "v0.1.0",
            "account": "approved-owner",
            "candidate_sha": SHA,
            "lock_sha256": publisher.sha256(self.checkout / "Cargo.lock"),
            "manifest_sha256": publisher.sha256(self.authority / "package-files.json"),
            "dry_runs_sha256": publisher.sha256(self.authority / "dry-runs.json"),
            "ci_sha256": publisher.sha256(self.authority / "ci-evidence.json"),
            "notes_sha256": publisher.sha256(self.authority / "release-notes.md"),
            "attempt": 1,
            "approval_id": "approved-attempt-1",
        }
        preflight = {
            key: self.approval[key]
            for key in (
                "candidate_sha", "lock_sha256", "manifest_sha256", "dry_runs_sha256", "ci_sha256",
                "crate", "version", "registry", "tag", "account",
            )
        }
        (self.authority / "preflight.json").write_text(
            json.dumps(preflight), encoding="utf-8"
        )
        self.approval["preflight_sha256"] = publisher.sha256(self.authority / "preflight.json")
        self.token = mock.patch.dict(os.environ, {"CARGO_REGISTRY_TOKEN": "test-token"})
        self.token.start()
        self.addCleanup(self.token.stop)
        self.git = mock.patch.object(
            publisher, "_git", side_effect=lambda _repo, *args: SHA if args[0] == "rev-parse" else ""
        )
        self.git.start()
        self.addCleanup(self.git.stop)
        self.cargo = mock.patch.object(publisher.shutil, "which", return_value=sys.executable)
        self.cargo.start()
        self.addCleanup(self.cargo.stop)

    def update_ci(self, change: object) -> None:
        path = self.authority / "ci-evidence.json"
        evidence = json.loads(path.read_text(encoding="utf-8"))
        change(evidence)
        path.write_text(json.dumps(evidence), encoding="utf-8")
        self.approval["ci_sha256"] = publisher.sha256(path)
        preflight_path = self.authority / "preflight.json"
        preflight = json.loads(preflight_path.read_text(encoding="utf-8"))
        preflight["ci_sha256"] = self.approval["ci_sha256"]
        preflight_path.write_text(json.dumps(preflight), encoding="utf-8")
        self.approval["preflight_sha256"] = publisher.sha256(preflight_path)

    def test_two_processes_admit_only_one_cargo_child(self) -> None:
        context = multiprocessing.get_context("spawn")
        start = context.Event()
        release = context.Event()
        results = context.Queue()
        workers = [
            context.Process(
                target=_worker,
                args=(
                    str(self.checkout), str(self.authority),
                    {**self.approval, "approval_id": f"caller-{index}"},
                    start, release, results,
                ),
            )
            for index in range(2)
        ]
        started = []
        try:
            for worker in workers:
                worker.start()
                started.append(worker)
            start.set()
            deadline = time.monotonic() + 10
            while not list(self.authority.glob("launched-*")) and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertEqual(len(list(self.authority.glob("launched-*"))), 1)
            loser = results.get(timeout=10)
            self.assertEqual(loser[0], "refused")
        finally:
            start.set()
            release.set()
            for worker in started:
                worker.join(timeout=10)
                if worker.is_alive():
                    worker.terminate()
                    worker.join(timeout=10)
        self.assertTrue(all(worker.exitcode == 0 for worker in workers))
        winner = results.get(timeout=10)
        self.assertEqual(winner, ("completed", 0))
        self.assertEqual(len(list(self.authority.glob("launched-*"))), 1)

    def test_pre_child_refusal_requires_new_approval(self) -> None:
        with mock.patch.object(
            publisher, "_check_inputs", side_effect=[None, None, publisher.ReleaseRefused("changed")]
        ):
            with self.assertRaisesRegex(publisher.ReleaseRefused, "pre-launch validation failed"):
                publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        events = publisher._read_events(self.authority / "attempts.jsonl")
        self.assertEqual([event["event"] for event in events], ["reserved", "pre_child_rejected"])
        newer = {**self.approval, "attempt": 2, "approval_id": "approved-attempt-2"}
        self.assertEqual(
            publisher.publish_once(self.checkout, self.authority, newer, launch=lambda *_: 0), 0
        )
        self.assertEqual(len([event for event in publisher._read_events(self.authority / "attempts.jsonl") if event["event"] == "reserved"]), 2)

    def test_ambiguous_launch_never_retries(self) -> None:
        def failed_launch(*_args: object) -> int:
            raise OSError("launch outcome unknown")

        with self.assertRaisesRegex(OSError, "launch outcome unknown"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=failed_launch)
        newer = {**self.approval, "attempt": 2, "approval_id": "approved-attempt-2"}
        with self.assertRaisesRegex(publisher.ReleaseRefused, "verify only"):
            publisher.publish_once(self.checkout, self.authority, newer, launch=lambda *_: 0)

    def test_partial_sentinel_never_launches(self) -> None:
        (self.authority / "admission.json").write_text("", encoding="utf-8")
        calls = []
        with self.assertRaisesRegex(publisher.ReleaseRefused, "incomplete or invalid"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: calls.append(1))
        self.assertEqual(calls, [])

    def test_partial_sentinel_after_pre_child_refusal_still_blocks_retry(self) -> None:
        with mock.patch.object(
            publisher, "_check_inputs", side_effect=[None, None, publisher.ReleaseRefused("changed")]
        ):
            with self.assertRaises(publisher.ReleaseRefused):
                publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        (self.authority / "admission.json").write_text("", encoding="utf-8")
        newer = {**self.approval, "attempt": 2, "approval_id": "approved-attempt-2"}
        with self.assertRaisesRegex(publisher.ReleaseRefused, "incomplete or invalid"):
            publisher.publish_once(self.checkout, self.authority, newer, launch=lambda *_: 0)

    def test_changed_dry_run_receipts_refuse_before_sentinel(self) -> None:
        (self.authority / "dry-runs.json").write_text('{"runs":["replaced"]}', encoding="utf-8")
        with self.assertRaisesRegex(publisher.ReleaseRefused, "dry-run receipts differ"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_sub90_ci_refuses_before_sentinel(self) -> None:
        self.update_ci(lambda evidence: evidence["jobs"]["macos"].update(covered=89))
        with self.assertRaisesRegex(publisher.ReleaseRefused, "below 90%"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_informational_ci_refuses_before_sentinel(self) -> None:
        self.update_ci(lambda evidence: evidence["jobs"]["linux"].update(strict=False))
        with self.assertRaisesRegex(publisher.ReleaseRefused, "strict result"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_pr_ci_refuses_before_sentinel(self) -> None:
        self.update_ci(lambda evidence: evidence.update(event="pull_request"))
        with self.assertRaisesRegex(publisher.ReleaseRefused, "main candidate"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_mixed_ci_attempt_refuses_before_sentinel(self) -> None:
        self.update_ci(lambda evidence: evidence["jobs"]["windows"].update(attempt=2))
        with self.assertRaisesRegex(publisher.ReleaseRefused, "strict result"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_duplicate_ci_job_id_refuses_before_sentinel(self) -> None:
        self.update_ci(lambda evidence: evidence["jobs"]["windows"].update(job_id=1))
        with self.assertRaisesRegex(publisher.ReleaseRefused, "must be distinct"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_candidate_outside_fetched_main_refuses_before_sentinel(self) -> None:
        def fake_git(_repo: Path, *args: str) -> str:
            if args[0] == "merge-base":
                raise subprocess.CalledProcessError(1, args)
            return SHA if args[0] == "rev-parse" else ""

        with mock.patch.object(publisher, "_git", side_effect=fake_git):
            with self.assertRaisesRegex(publisher.ReleaseRefused, "not an ancestor"):
                publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_manual_ci_run_on_candidate_branch_is_accepted(self) -> None:
        self.update_ci(lambda evidence: evidence.update(event="workflow_dispatch", ref="refs/heads/release-candidate"))
        self.assertEqual(
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0), 0
        )

    def test_incomplete_event_line_blocks_retry(self) -> None:
        (self.authority / "admission.json").write_text(
            json.dumps({"registry": "crates-io", "crate": "async-xpty", "version": "0.1.0"}),
            encoding="utf-8",
        )
        (self.authority / "attempts.jsonl").write_text(
            json.dumps({"event": "pre_child_rejected", "attempt": 1, "approval_id": "approved-attempt-1"}),
            encoding="utf-8",
        )
        newer = {**self.approval, "attempt": 2, "approval_id": "approved-attempt-2"}
        with self.assertRaisesRegex(publisher.ReleaseRefused, "incomplete line"):
            publisher.publish_once(self.checkout, self.authority, newer, launch=lambda *_: 0)

    def test_reused_approval_identifier_refuses_retry(self) -> None:
        with mock.patch.object(
            publisher, "_check_inputs", side_effect=[None, None, publisher.ReleaseRefused("changed")]
        ):
            with self.assertRaises(publisher.ReleaseRefused):
                publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        newer = {**self.approval, "attempt": 2}
        with self.assertRaisesRegex(publisher.ReleaseRefused, "already used"):
            publisher.publish_once(self.checkout, self.authority, newer, launch=lambda *_: 0)

    def test_changed_lock_refuses_before_sentinel(self) -> None:
        (self.checkout / "Cargo.lock").write_text("new resolution\n", encoding="utf-8")
        with self.assertRaisesRegex(publisher.ReleaseRefused, "Cargo.lock differs"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_authenticated_command_skips_verification_build(self) -> None:
        commands: list[list[str]] = []

        def fake_cargo(command: list[str], _repo: Path, env: dict[str, str]) -> int:
            commands.append(command)
            self.assertEqual(env["CARGO_REGISTRY_TOKEN"], "test-token")
            return 0

        self.assertEqual(
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=fake_cargo),
            0,
        )
        self.assertEqual(len(commands), 1)
        self.assertEqual(
            commands[0][1:],
            [
                "--config",
                'registry.credential-provider="cargo:token"',
                "publish",
                "--no-verify",
                "--locked",
                "--registry",
                "crates-io",
            ],
        )

    def test_cli_refuses_missing_approval_without_upload(self) -> None:
        result = subprocess.run(
            [sys.executable, str(Path(publisher.__file__)), "--checkout", str(self.checkout), "--authority", str(self.authority)],
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Upload not started", result.stderr)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_cli_success_reserves_before_launching_cargo(self) -> None:
        (self.authority / "approval.json").write_text(json.dumps(self.approval), encoding="utf-8")
        child = mock.Mock()
        child.wait.return_value = 0
        with mock.patch.object(
            sys,
            "argv",
            [
                str(Path(publisher.__file__)),
                "--checkout",
                str(self.checkout),
                "--authority",
                str(self.authority),
            ],
        ), mock.patch.object(publisher.subprocess, "Popen", return_value=child) as launched:
            self.assertEqual(publisher.main(), 0)
        self.assertEqual(launched.call_count, 1)
        self.assertEqual(launched.call_args.kwargs["cwd"], self.checkout.resolve())
        self.assertEqual(
            [event["event"] for event in publisher._read_events(self.authority / "attempts.jsonl")],
            ["reserved", "launching", "finished"],
        )
        self.assertTrue((self.authority / "admission.json").exists())


class VerifyCrateTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.archive = Path(self.temporary.name) / "async-xpty-0.1.0.crate"

    def make_archive(self, names: list[str], *, link: bool = False) -> None:
        with tarfile.open(self.archive, "w:gz") as package:
            for name in names:
                entry = tarfile.TarInfo(name)
                if link:
                    entry.type = tarfile.SYMTYPE
                    entry.linkname = "outside"
                    package.addfile(entry)
                else:
                    entry.size = 5
                    package.addfile(entry, io.BytesIO(b"hello"))

    def test_inventory_and_cli_verification(self) -> None:
        self.make_archive(["async-xpty-0.1.0/README.md"])
        files, _checksum = verify_crate.archive_files(self.archive, "async-xpty", "0.1.0")
        self.assertEqual(
            files,
            {"README.md": "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"},
        )
        manifest = self.archive.with_suffix(".json")
        with mock.patch.object(
            sys, "argv",
            ["verify_crate.py", "manifest", "--archive", str(self.archive), "--crate", "async-xpty", "--version", "0.1.0", "--manifest", str(manifest)],
        ):
            self.assertEqual(verify_crate.main(), 0)
        self.assertEqual(json.loads(manifest.read_text(encoding="utf-8"))["files"], files)
        with mock.patch.object(
            sys, "argv",
            ["verify_crate.py", "verify", "--archive", str(self.archive), "--crate", "async-xpty", "--version", "0.1.0", "--manifest", str(manifest), "--checksum", publisher.sha256(self.archive)],
        ):
            self.assertEqual(verify_crate.main(), 0)

    def test_duplicate_archive_entry_is_rejected(self) -> None:
        self.make_archive(["async-xpty-0.1.0/README.md", "async-xpty-0.1.0/README.md"])
        with self.assertRaisesRegex(verify_crate.InvalidCrate, "duplicate"):
            verify_crate.archive_files(self.archive, "async-xpty", "0.1.0")

    def test_parent_path_is_rejected(self) -> None:
        self.make_archive(["async-xpty-0.1.0/../outside"])
        with self.assertRaisesRegex(verify_crate.InvalidCrate, "unsafe"):
            verify_crate.archive_files(self.archive, "async-xpty", "0.1.0")

    def test_link_is_rejected_without_following_it(self) -> None:
        self.make_archive(["async-xpty-0.1.0/README.md"], link=True)
        with self.assertRaisesRegex(verify_crate.InvalidCrate, "unsupported"):
            verify_crate.archive_files(self.archive, "async-xpty", "0.1.0")

    def test_missing_gzip_footer_is_rejected(self) -> None:
        self.make_archive(["async-xpty-0.1.0/README.md"])
        self.archive.write_bytes(self.archive.read_bytes()[:-8])
        with self.assertRaisesRegex(verify_crate.InvalidCrate, "gzip stream"):
            verify_crate.archive_files(self.archive, "async-xpty", "0.1.0")

    def test_missing_tar_terminator_is_rejected(self) -> None:
        self.make_archive(["async-xpty-0.1.0/README.md"])
        content = gzip.decompress(self.archive.read_bytes())
        with tarfile.open(fileobj=io.BytesIO(content), mode="r:") as package:
            list(package)
            end_of_entries = package.offset
        self.archive.write_bytes(gzip.compress(content[:end_of_entries], mtime=0))
        with self.assertRaisesRegex(verify_crate.InvalidCrate, "TAR trailer"):
            verify_crate.archive_files(self.archive, "async-xpty", "0.1.0")

    def test_windows_reserved_archive_names_are_rejected(self) -> None:
        for name in ("CON.txt", "folder/name.", "folder/C:outside"):
            with self.subTest(name=name):
                self.make_archive([f"async-xpty-0.1.0/{name}"])
                with self.assertRaisesRegex(verify_crate.InvalidCrate, "unsafe"):
                    verify_crate.archive_files(self.archive, "async-xpty", "0.1.0")


if __name__ == "__main__":
    unittest.main()
