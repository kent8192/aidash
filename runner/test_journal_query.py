"""Journal Query runs without a writable Working Area."""
import tempfile
import unittest
import hashlib
import os
from pathlib import Path
from unittest.mock import patch


os.environ.setdefault("AIDASH_OUTPUT_BYTES", "1024")
import collector
import journal_access


class JournalRefreshTest(unittest.TestCase):
    def test_refresh_is_atomic_verified_and_safe_to_retry(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "journal.jsonl").write_bytes(b"old\n")
            token = "f3440a5b-f64a-4773-b33d-0d3c0ab0901f"
            new = b'{"seq":2}\n'
            (root / ".stage-old").write_bytes(b"withdrawn")
            with patch.object(collector, "JOURNAL", root):
                collector.stage_journal(token, 0, new[:4])
                self.assertFalse((root / ".stage-old").exists())
                collector.stage_journal(token, 0, new[:4])
                collector.stage_journal(token, 4, new[4:])
                with self.assertRaises(ValueError):
                    collector.commit_journal(token, len(new), "0" * 64)
                self.assertEqual((root / "journal.jsonl").read_bytes(), b"old\n")
                digest = hashlib.sha256(new).hexdigest()
                collector.commit_journal(token, len(new), digest)
                collector.commit_journal(token, len(new), digest)
                self.assertEqual((root / "journal.jsonl").read_bytes(), new)
                with patch.object(journal_access, "JOURNAL_PATH", root / "journal.jsonl"):
                    self.assertEqual(journal_access.journal(), [{"seq": 2}])
                    (root / "journal.jsonl").write_text('{"seq":3}\n')
                    self.assertEqual(journal_access.journal(), [{"seq": 3}])

    def test_conflicting_chunks_do_not_replace_installed_journal(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "journal.jsonl").write_bytes(b"old")
            token = "f3440a5b-f64a-4773-b33d-0d3c0ab0901f"
            with patch.object(collector, "JOURNAL", root):
                collector.stage_journal(token, 0, b"new")
                with self.assertRaises(ValueError):
                    collector.stage_journal(token, 0, b"bad")
                self.assertEqual((root / "journal.jsonl").read_bytes(), b"old")
