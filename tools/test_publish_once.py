"""Behavior checks for the one-shot release entry point, without an upload."""

from __future__ import annotations

import json
import multiprocessing
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

from tools import publish_once as publisher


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
        self.approval: dict[str, object] = {
            "authority_dir": str(self.authority.resolve()),
            "registry": "crates-io",
            "crate": "async-xpty",
            "version": "0.1.0",
            "candidate_sha": SHA,
            "lock_sha256": publisher.sha256(self.checkout / "Cargo.lock"),
            "manifest_sha256": publisher.sha256(self.authority / "package-files.json"),
            "notes_sha256": publisher.sha256(self.authority / "release-notes.md"),
            "attempt": 1,
            "approval_id": "approved-attempt-1",
        }
        preflight = {
            key: self.approval[key]
            for key in ("candidate_sha", "lock_sha256", "manifest_sha256", "crate", "version", "registry")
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

    def test_two_processes_admit_only_one_cargo_child(self) -> None:
        context = multiprocessing.get_context("spawn")
        start = context.Event()
        release = context.Event()
        results = context.Queue()
        workers = [
            context.Process(
                target=_worker,
                args=(str(self.checkout), str(self.authority), self.approval, start, release, results),
            )
            for _ in range(2)
        ]
        for worker in workers:
            worker.start()
        try:
            start.set()
            deadline = time.monotonic() + 10
            while not list(self.authority.glob("launched-*")) and time.monotonic() < deadline:
                time.sleep(0.02)
            self.assertEqual(len(list(self.authority.glob("launched-*"))), 1)
            loser = results.get(timeout=10)
            self.assertEqual(loser[0], "refused")
        finally:
            release.set()
            for worker in workers:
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
        with self.assertRaisesRegex(publisher.ReleaseRefused, "verify only"):
            publisher.publish_once(self.checkout, self.authority, self.approval, launch=lambda *_: calls.append(1))
        self.assertEqual(calls, [])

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


if __name__ == "__main__":
    unittest.main()
