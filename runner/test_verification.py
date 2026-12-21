"""Verify collector output, deadlines and start stamps."""
import base64
import contextlib
import hashlib
import io
import json
import os
import tempfile
import time
import unittest
import uuid
from pathlib import Path
from unittest.mock import Mock, patch

os.environ.setdefault("AIDASH_OUTPUT_BYTES", "1024")
import collector


class CommandOutputTest(unittest.TestCase):
    def logs(self):
        stdout = io.StringIO()
        with patch.object(collector.sys, "argv", ["collector.py", "logs", "1000", "final"]), \
                contextlib.redirect_stdout(stdout):
            collector.logs(1000)
        captured = json.loads(stdout.getvalue())
        return base64.b64decode(captured["stdout"]), captured["truncated"]

    def test_final_output_reports_when_the_stored_prefix_is_truncated(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            with patch.multiple(collector, OUTPUT=root / "output.bin", OUTPUT_STATE=root / "output.state",
                                OUTPUT_LIMIT=8):
                collector.append_output(b"compiling crates\n")
                collector.append_output(b"test result: FAILED")
                self.assertEqual(self.logs(), (b"compilin", True))

    def test_a_running_preview_returns_the_end_of_the_stored_output_with_its_offset(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            with patch.multiple(collector, OUTPUT=root / "output.bin", OUTPUT_STATE=root / "output.state",
                                OUTPUT_LIMIT=64):
                collector.append_output(b"abcdef")
                stdout = io.StringIO()
                with patch.object(collector.sys, "argv", ["collector.py", "logs", "3", "window"]), \
                        contextlib.redirect_stdout(stdout):
                    collector.logs(3)
                captured = json.loads(stdout.getvalue())
                self.assertEqual(base64.b64decode(captured["stdout"]), b"def")
                self.assertEqual(captured["offset"], 3)

    def test_a_running_preview_starts_at_a_utf8_boundary(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            with patch.multiple(collector, OUTPUT=root / "output.bin", OUTPUT_STATE=root / "output.state",
                                OUTPUT_LIMIT=64):
                collector.append_output("aébc".encode())
                stdout = io.StringIO()
                with patch.object(collector.sys, "argv", ["collector.py", "logs", "3", "window"]), \
                        contextlib.redirect_stdout(stdout):
                    collector.logs(3)
                captured = json.loads(stdout.getvalue())
                self.assertEqual((captured["offset"], base64.b64decode(captured["stdout"]).decode()), (3, "bc"))

    def test_a_running_preview_keeps_standalone_invalid_bytes(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            with patch.multiple(collector, OUTPUT=root / "output.bin", OUTPUT_STATE=root / "output.state",
                                OUTPUT_LIMIT=64):
                collector.append_output(b"a\x80b")
                stdout = io.StringIO()
                with patch.object(collector.sys, "argv", ["collector.py", "logs", "2", "window"]), \
                        contextlib.redirect_stdout(stdout):
                    collector.logs(2)
                captured = json.loads(stdout.getvalue())
                self.assertEqual((captured["offset"], base64.b64decode(captured["stdout"])), (1, b"\x80b"))

    def test_python_preview_keeps_a_complete_utf8_tail_and_absolute_offset(self):
        import importlib
        with patch.dict("sys.modules", {"jupyter_client": Mock()}):
            python_cells = importlib.import_module("python_cells")
        offset, data = python_cells.output_window("aébc".encode(), 3)
        self.assertEqual((offset, data.decode()), (3, "bc"))

    def test_short_output_is_returned_whole(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            with patch.multiple(collector, OUTPUT=root / "output.bin", OUTPUT_STATE=root / "output.state",
                                OUTPUT_LIMIT=64):
                collector.append_output(b"ok\n")
                self.assertEqual(self.logs(), (b"ok\n", False))


class DeadlineTest(unittest.TestCase):
    """Command deadlines and cancellation use the recorded timeout result."""

    def probe(self, root, control):
        handler = object.__new__(collector.Health)
        handler.server = Mock(startup_deadline=0)
        handler.send_response = Mock()
        handler.end_headers = Mock()
        with patch.multiple(collector, CONTROL=root / "control.json", EXPIRED=root / "deadline.expired"):
            collector.save(collector.CONTROL, control)
            handler.do_GET()
        return handler.send_response.call_args.args[0]

    def test_a_deadline_that_expires_while_running_is_recorded(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            self.assertEqual(self.probe(root, {"deadline": time.monotonic() + 60, "cancelled": False}), 200)
            self.assertFalse((root / "deadline.expired").exists())
            self.assertEqual(self.probe(root, {"deadline": time.monotonic() - 1, "cancelled": False}), 503)
            self.assertTrue((root / "deadline.expired").exists())

    def test_a_cancellation_is_not_a_timeout(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            self.assertEqual(self.probe(root, {"cancelled": True, "deadline": 0}), 503)
            self.assertFalse((root / "deadline.expired").exists())

    def watch(self, root, control, kind="shell", connections=0):
        with patch.multiple(collector, CONTROL=root / "control.json", REQUEST=root / "request.json",
                            EXPIRED=root / "deadline.expired", OUTPUT=root / "output.bin",
                            OUTPUT_STATE=root / "output.state"):
            collector.save(collector.CONTROL, control)
            collector.save(collector.REQUEST, {"kind": kind})
            collector.save(collector.OUTPUT_STATE, {"total": 0, "stored": 0, "connections": connections})
            return collector.expire_if_running()

    def test_a_deadline_passed_with_the_command_running_is_recorded_without_a_probe(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            self.assertFalse(self.watch(root, {"deadline": time.monotonic() + 60, "cancelled": False}, connections=1))
            self.assertFalse((root / "deadline.expired").exists())
            self.assertTrue(self.watch(root, {"deadline": time.monotonic() - 1, "cancelled": False}, connections=1))
            self.assertTrue((root / "deadline.expired").exists())

    def test_a_stream_closing_after_the_deadline_records_it(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            with patch.multiple(collector, CONTROL=root / "control.json", REQUEST=root / "request.json",
                                EXPIRED=root / "deadline.expired"):
                collector.save(collector.REQUEST, {"kind": "shell"})
                collector.save(collector.CONTROL, {"deadline": time.monotonic() + 60, "cancelled": False})
                collector.expire_if_late()
                self.assertFalse((root / "deadline.expired").exists())
                collector.save(collector.CONTROL, {"deadline": time.monotonic() - 1, "cancelled": True})
                collector.expire_if_late()
                self.assertFalse((root / "deadline.expired").exists())
                collector.save(collector.CONTROL, {"deadline": time.monotonic() - 1, "cancelled": False})
                collector.expire_if_late()
                self.assertTrue((root / "deadline.expired").exists())

    def test_a_command_that_exited_before_its_deadline_did_not_time_out(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            self.assertTrue(self.watch(root, {"deadline": time.monotonic() - 1, "cancelled": False}))
            self.assertFalse((root / "deadline.expired").exists())

    def test_the_watcher_records_no_timeout_for_cancellations_or_python_sessions(self):
        for control, kind in (({"deadline": 0, "cancelled": True}, "shell"),
                              ({"deadline": time.monotonic() - 1, "cancelled": False}, "python")):
            with tempfile.TemporaryDirectory() as root:
                root = Path(root)
                self.assertTrue(self.watch(root, control, kind=kind, connections=1))
                self.assertFalse((root / "deadline.expired").exists())

    def test_final_logs_report_the_deadline(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            with patch.multiple(collector, OUTPUT=root / "output.bin", OUTPUT_STATE=root / "output.state",
                                EXPIRED=root / "deadline.expired"):
                collector.append_output(b"slow\n")
                for expired in (False, True):
                    if expired:
                        (root / "deadline.expired").touch()
                    stdout = io.StringIO()
                    with patch.object(collector.sys, "argv", ["collector.py", "logs", "1000", "final"]), \
                            contextlib.redirect_stdout(stdout):
                        collector.logs(1000)
                    self.assertEqual(json.loads(stdout.getvalue())["deadline_expired"], expired)


if __name__ == "__main__":
    unittest.main()


class StartStampTest(unittest.TestCase):
    """The command start stamp survives a controller restart."""

    def hydrate(self, root, incoming):
        stdout = io.StringIO()
        with patch.multiple(collector, CONTROL=root / "control.json", REQUEST=root / "request.json",
                            ROOTS={"working": root / "work", "references": root, "received": root}), \
                patch.object(collector.sys, "stdin", io.StringIO(json.dumps(incoming))), \
                contextlib.redirect_stdout(stdout):
            collector.hydrate()
        return json.loads(stdout.getvalue())

    def test_a_staged_document_larger_than_the_working_allowance_hydrates(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            data = b"%PDF-" + b"x" * 4096
            (root / "original").write_bytes(data)
            original = {"file_id": str(uuid.uuid4()), "path": "original", "scope": "references",
                        "size": len(data), "digest": hashlib.sha256(data).hexdigest()}
            incoming = {"digest": "d", "kind": "shell", "code": "python -I /opt/aidash/extract.py 150",
                        "processes": 16, "files": [original], "working_bytes": 1024, "seconds": 180}
            self.assertTrue(self.hydrate(root, incoming)["accepted"])
            (root / "request.json").unlink()
            (root / "work").mkdir()
            (root / "work" / "big").write_bytes(data)
            working = dict(original, path="big", scope="working")
            with self.assertRaisesRegex(ValueError, "file integrity or quota"):
                self.hydrate(root, dict(incoming, files=[working]))

    def test_a_repeated_hydrate_returns_the_original_start(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            incoming = {"digest": "d", "kind": "shell", "code": "make test", "processes": 16,
                        "files": [], "working_bytes": 1 << 20, "seconds": 60}
            first = self.hydrate(root, incoming)
            self.assertTrue(first["accepted"])
            self.assertIsInstance(first["started_at"], float)
            self.assertEqual(self.hydrate(root, incoming)["started_at"], first["started_at"])
            # A controller that restarts after the command ended reads it back.
            stdout = io.StringIO()
            with patch.multiple(collector, CONTROL=root / "control.json", REQUEST=root / "request.json"), \
                    contextlib.redirect_stdout(stdout):
                collector.prepared()
            self.assertEqual(json.loads(stdout.getvalue()), {"digest": "d", "started_at": first["started_at"]})
