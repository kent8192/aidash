"""Exercise both converter commands with real Office and PDF files."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

import documents


class DocumentTests(unittest.TestCase):
    def test_creation_and_extraction_through_the_command(self):
        # Use the same command body as the image, with an isolated Scratch root.
        # The native Runner always supplies /work, which this test process does not mount.
        command = (
            'from pathlib import Path; import sys; '
            'sys.path.insert(0, sys.argv[1]); import documents; '
            'del sys.argv[1]; documents.main(Path.cwd())'
        )
        for extension, content, expected in [
            ('.docx', 'Review summary\nThe total is twelve.\n', 'The total is twelve.'),
            ('.xlsx', 'Name,Value\nTotal,=1+11\n', '=1+11'),
            ('.pptx', 'Review\nFirst slide\n\nConclusion\nThe total is twelve.\n', 'The total is twelve.'),
            ('.pdf', 'Review\nThe total is twelve.\n', 'The total is twelve.'),
        ]:
            with self.subTest(extension=extension), tempfile.TemporaryDirectory() as folder:
                scratch = Path(folder).resolve()
                (scratch / 'source data').write_text(content, encoding='utf-8')
                path = 'review copy' + extension
                for action, source, target in [
                    ('create', 'source data', path),
                    ('read', path, 'review.txt'),
                ]:
                    result = subprocess.run(
                        [sys.executable, '-I', '-c', command,
                         str(Path(documents.__file__).resolve().parent), action, source, target],
                        cwd=scratch, check=True, capture_output=True, text=True,
                    )
                    self.assertEqual(json.loads(result.stdout)['state'], 'ready')
                self.assertIn(expected, (scratch / 'review.txt').read_text(encoding='utf-8'))
                if extension == '.xlsx':
                    from openpyxl import load_workbook

                    workbook = load_workbook(scratch / path, read_only=True)
                    self.addCleanup(workbook.close)
                    self.assertEqual(workbook.active['B2'].data_type, 's')

    def test_failed_conversion_leaves_existing_files_untouched(self):
        with tempfile.TemporaryDirectory() as folder:
            scratch = Path(folder).resolve()
            (scratch / 'broken.docx').write_text('not a document')
            original = scratch / 'existing.txt'
            original.write_text('existing')
            with self.assertRaisesRegex(ValueError, 'already exists'):
                documents.convert(scratch, scratch, 'read', 'broken.docx', 'existing.txt')
            self.assertEqual(original.read_text(), 'existing')
            with self.assertRaisesRegex(ValueError, 'unsupported'):
                documents.convert(scratch, scratch, 'read', 'broken.docx', 'new.txt')
            self.assertFalse((scratch / 'new.txt').exists())
            self.assertEqual(set(os.listdir(scratch)), {'broken.docx', 'existing.txt'})

    def test_office_archive_expansion_limit_is_enforced(self):
        import zipfile
        import extract

        with tempfile.TemporaryDirectory() as folder:
            scratch = Path(folder).resolve()
            archive_path = scratch / 'bomb.docx'
            with zipfile.ZipFile(archive_path, 'w', compression=zipfile.ZIP_DEFLATED) as archive:
                archive.writestr('[Content_Types].xml', '<Types/>')
                archive.writestr('word/document.xml', b'A' * (extract.MAXIMUM_EXPANDED_BYTES + 1))
            with self.assertRaisesRegex(ValueError, 'expanded_size_limit'):
                documents.convert(scratch, scratch, 'read', 'bomb.docx', 'out.txt')
            self.assertFalse((scratch / 'out.txt').exists())


if __name__ == '__main__':
    unittest.main()
