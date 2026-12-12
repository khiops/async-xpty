"""Behavior checks for the one-shot release entry point, without an upload."""

from __future__ import annotations

import gzip
import hashlib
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


def _digest_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def _worker(
    checkout: str,
    authority: str,
    approval: dict[str, object],
    cargo: str,
    start: multiprocessing.synchronize.Event,
    results: multiprocessing.Queue,
) -> None:
    os.environ["CARGO_REGISTRY_TOKEN"] = "test-token"
    os.environ["XPTY_TEST_AUTHORITY"] = authority
    with mock.patch.object(publisher, "_git", side_effect=lambda _repo, *args: SHA if args[0] == "rev-parse" else ""), mock.patch.object(
        publisher.shutil, "which", return_value=cargo
    ):
        start.wait(10)
        try:
            result = publisher.publish_once(Path(checkout), Path(authority), approval)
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
        package_files = {
            "README.md": hashlib.sha256(b"README example\n").hexdigest(),
            "Cargo.lock": _digest_file(self.checkout / "Cargo.lock"),
            ".cargo_vcs_info.json": hashlib.sha256(
                json.dumps({"git": {"sha1": SHA}}).encode("utf-8")
            ).hexdigest(),
        }
        (self.authority / "package-files.json").write_text(
            json.dumps({"crate": "async-xpty", "version": "0.1.0", "files": package_files}),
            encoding="utf-8",
        )
        manifest_hash = _digest_file(self.authority / "package-files.json")
        (self.authority / "dry-runs.json").write_text(
            json.dumps({
                "package_list": list(package_files),
                "runs": [
                    {
                        "output_root": str(root / f"dry-run-{number}"),
                        "exit_code": 0,
                        "warning": "aborting upload due to dry run",
                        "archive_sha256": str(number) * 64,
                        "manifest_sha256": manifest_hash,
                        "lock_sha256": package_files["Cargo.lock"],
                        "vcs_sha": SHA,
                    }
                    for number in (1, 2)
                ],
                "consumer": {
                    "exit_code": 0,
                    "manifest_sha256": manifest_hash,
                    "dependency": 'async-xpty = "=0.1.0"',
                },
            }),
            encoding="utf-8",
        )
        evidence = {
            "repository": "khiops/async-xpty",
            "workflow": "CI",
            "conclusion": "success",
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
            "lock_sha256": _digest_file(self.checkout / "Cargo.lock"),
            "manifest_sha256": _digest_file(self.authority / "package-files.json"),
            "dry_runs_sha256": _digest_file(self.authority / "dry-runs.json"),
            "ci_sha256": _digest_file(self.authority / "ci-evidence.json"),
            "notes_sha256": _digest_file(self.authority / "release-notes.md"),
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
        self.approval["preflight_sha256"] = _digest_file(self.authority / "preflight.json")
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
        self.approval["ci_sha256"] = _digest_file(path)
        preflight_path = self.authority / "preflight.json"
        preflight = json.loads(preflight_path.read_text(encoding="utf-8"))
        preflight["ci_sha256"] = self.approval["ci_sha256"]
        preflight_path.write_text(json.dumps(preflight), encoding="utf-8")
        self.approval["preflight_sha256"] = _digest_file(preflight_path)

    def update_receipt(self, name: str, value: object, approval_key: str) -> None:
        path = self.authority / name
        path.write_text(json.dumps(value), encoding="utf-8")
        self.approval[approval_key] = _digest_file(path)
        preflight_path = self.authority / "preflight.json"
        preflight = json.loads(preflight_path.read_text(encoding="utf-8"))
        preflight[approval_key] = self.approval[approval_key]
        preflight_path.write_text(json.dumps(preflight), encoding="utf-8")
        self.approval["preflight_sha256"] = _digest_file(preflight_path)

    def test_two_processes_admit_only_one_cargo_child(self) -> None:
        fake_child = self.authority / "fake_cargo.py"
        fake_child.write_text(
            "import json, os, pathlib, sys, time\n"
            "root = pathlib.Path(os.environ['XPTY_TEST_AUTHORITY'])\n"
            "events = [json.loads(line) for line in (root / 'attempts.jsonl').read_text().splitlines()]\n"
            "if [event['event'] for event in events] != ['reserved', 'launching'] or not (root / 'admission.json').is_file():\n"
            "    sys.exit(31)\n"
            "(root / ('launched-' + str(os.getpid()))).write_text('1')\n"
            "deadline = time.monotonic() + 10\n"
            "while not (root / 'release-child').exists() and time.monotonic() < deadline:\n"
            "    time.sleep(0.02)\n"
            "sys.exit(0 if (root / 'release-child').exists() else 32)\n",
            encoding="utf-8",
        )
        if os.name == "nt":
            cargo = self.authority / "cargo.cmd"
            cargo.write_text(f'@echo off\n"{sys.executable}" "{fake_child}"\n', encoding="ascii")
        else:
            cargo = self.authority / "cargo"
            cargo.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{fake_child}"\n', encoding="utf-8")
            cargo.chmod(0o700)
        context = multiprocessing.get_context("spawn")
        start = context.Event()
        results = context.Queue()
        workers = [
            context.Process(
                target=_worker,
                args=(
                    str(self.checkout), str(self.authority),
                    {**self.approval, "approval_id": f"caller-{index}"},
                    str(cargo), start, results,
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
            with self.assertRaisesRegex(publisher.ReleaseRefused, "holds the lock"):
                with publisher._exclusive_lock(self.authority / "release.lock"):
                    pass
            loser = results.get(timeout=10)
            self.assertEqual(loser[0], "refused")
        finally:
            start.set()
            (self.authority / "release-child").write_text("1", encoding="ascii")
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
        receipts = json.loads((self.authority / "dry-runs.json").read_text(encoding="utf-8"))
        for number, run in enumerate(receipts["runs"], start=1):
            run["output_root"] = str(self.authority / f"repeat-dry-run-{number}")
        self.update_receipt("dry-runs.json", receipts, "dry_runs_sha256")
        newer = {**self.approval, "attempt": 2, "approval_id": "approved-attempt-2"}
        self.assertEqual(
            publisher.publish_once(self.checkout, self.authority, newer, launch=lambda *_: 0), 0
        )
        self.assertEqual(len([event for event in publisher._read_events(self.authority / "attempts.jsonl") if event["event"] == "reserved"]), 2)

    def test_pre_child_refusal_requires_fresh_preflight(self) -> None:
        with mock.patch.object(
            publisher, "_check_inputs", side_effect=[None, None, publisher.ReleaseRefused("changed")]
        ):
            with self.assertRaises(publisher.ReleaseRefused):
                publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        newer = {**self.approval, "attempt": 2, "approval_id": "approved-attempt-2"}
        with self.assertRaisesRegex(publisher.ReleaseRefused, "fresh preflight"):
            publisher.publish_once(self.checkout, self.authority, newer, launch=lambda *_: 0)

    def test_json_format_change_invalidates_approved_bytes(self) -> None:
        path = self.authority / "ci-evidence.json"
        path.write_text(path.read_text(encoding="utf-8") + " ", encoding="utf-8")
        with self.assertRaisesRegex(publisher.ReleaseRefused, "CI evidence differs"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)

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

    def test_approved_empty_manifest_refuses_before_sentinel(self) -> None:
        self.update_receipt("package-files.json", {"files": {}}, "manifest_sha256")
        with self.assertRaisesRegex(publisher.ReleaseRefused, "package manifest"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_approved_empty_dry_runs_refuse_before_sentinel(self) -> None:
        self.update_receipt("dry-runs.json", {"runs": []}, "dry_runs_sha256")
        with self.assertRaisesRegex(publisher.ReleaseRefused, "dry-run receipts"):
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

    def test_boolean_job_attempt_refuses_before_sentinel(self) -> None:
        self.update_ci(lambda evidence: evidence["jobs"]["windows"].update(attempt=True))
        with self.assertRaisesRegex(publisher.ReleaseRefused, "strict result"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_cancelled_ci_run_refuses_before_sentinel(self) -> None:
        self.update_ci(lambda evidence: evidence.update(conclusion="cancelled"))
        with self.assertRaisesRegex(publisher.ReleaseRefused, "CI run"):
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

    def test_orphan_pre_child_refusal_blocks_retry(self) -> None:
        (self.authority / "admission.json").write_text(
            json.dumps({"registry": "crates-io", "crate": "async-xpty", "version": "0.1.0"}),
            encoding="utf-8",
        )
        (self.authority / "attempts.jsonl").write_text(
            json.dumps({"event": "pre_child_rejected", "attempt": 1, "approval_id": "approved-attempt-1"}) + "\n",
            encoding="utf-8",
        )
        newer = {**self.approval, "attempt": 2, "approval_id": "approved-attempt-2"}
        with self.assertRaisesRegex(publisher.ReleaseRefused, "attempt ledger"):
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

    def test_cli_check_only_validates_without_token_or_reservation(self) -> None:
        (self.authority / "approval.json").write_text(json.dumps(self.approval), encoding="utf-8")
        with mock.patch.dict(os.environ, {"CARGO_REGISTRY_TOKEN": ""}), mock.patch.object(
            sys, "argv",
            ["publish_once.py", "--checkout", str(self.checkout), "--authority", str(self.authority), "--check-only"],
        ):
            self.assertEqual(publisher.main(), 0)
        self.assertFalse((self.authority / "admission.json").exists())

    def test_cli_check_only_refuses_dirty_checkout(self) -> None:
        (self.authority / "approval.json").write_text(json.dumps(self.approval), encoding="utf-8")

        def fake_git(_repo: Path, *args: str) -> str:
            if args[0] == "status":
                return " M README.md"
            return SHA if args[0] == "rev-parse" else ""

        with mock.patch.object(publisher, "_git", side_effect=fake_git), mock.patch.object(
            sys, "argv",
            ["publish_once.py", "--checkout", str(self.checkout), "--authority", str(self.authority), "--check-only"],
        ):
            self.assertEqual(publisher.main(), 1)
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

    def test_interrupted_wait_keeps_cargo_under_the_lock(self) -> None:
        child = mock.Mock()
        child.wait.side_effect = [KeyboardInterrupt(), 0]
        with mock.patch.object(publisher.subprocess, "Popen", return_value=child):
            self.assertEqual(publisher.publish_once(self.checkout, self.authority, self.approval), 0)
        self.assertEqual(child.wait.call_count, 2)
        self.assertEqual(
            [event["event"] for event in publisher._read_events(self.authority / "attempts.jsonl")],
            ["reserved", "launching", "finished"],
        )


class VerifyCrateTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.archive = Path(self.temporary.name) / "async-xpty-0.1.0.crate"

    def make_archive(self, names: list[str], *, link: bool = False, directories: list[str] | None = None) -> None:
        with tarfile.open(self.archive, "w:gz") as package:
            for name in directories or []:
                entry = tarfile.TarInfo(name)
                entry.type = tarfile.DIRTYPE
                package.addfile(entry)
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

    def test_duplicate_root_directory_is_rejected(self) -> None:
        self.make_archive(
            ["async-xpty-0.1.0/README.md"],
            directories=["async-xpty-0.1.0/", "async-xpty-0.1.0/"],
        )
        with self.assertRaisesRegex(verify_crate.InvalidCrate, "duplicate"):
            verify_crate.archive_files(self.archive, "async-xpty", "0.1.0")

    def test_file_cannot_also_be_a_directory(self) -> None:
        self.make_archive(
            ["async-xpty-0.1.0/README.md"],
            directories=["async-xpty-0.1.0/README.md/nested/"],
        )
        with self.assertRaisesRegex(verify_crate.InvalidCrate, "file.*directory|directory.*file"):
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
        for name in ("CON.txt", "folder/name.", "folder/C:outside", "folder/name?bad", "folder/name*bad", "folder/name|bad"):
            with self.subTest(name=name):
                self.make_archive([f"async-xpty-0.1.0/{name}"])
                with self.assertRaisesRegex(verify_crate.InvalidCrate, "unsafe"):
                    verify_crate.archive_files(self.archive, "async-xpty", "0.1.0")


if __name__ == "__main__":
    unittest.main()
