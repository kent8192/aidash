"""Journal Query runs without a writable Working Area."""
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import journal_access


class JournalAccessTest(unittest.TestCase):
    def test_journal_reads_installed_jsonl_entries(self):
        with tempfile.TemporaryDirectory() as directory:
            journal_path = Path(directory) / "journal.jsonl"
            journal_path.write_text('{"seq":2}\n')
            with patch.object(journal_access, "JOURNAL_PATH", journal_path):
                self.assertEqual(journal_access.journal(), [{"seq": 2}])
                journal_path.write_text('{"seq":3}\n')
                self.assertEqual(journal_access.journal(), [{"seq": 3}])


if __name__ == "__main__":
    unittest.main()
