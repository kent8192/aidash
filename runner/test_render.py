"""`file_read` page images: one PDF page drawn at 150 dpi by poppler (#1168 decision 8)."""
import shutil
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))

from sandbox_test_binary import render  # noqa: E402
from test_extract import write_pdf  # noqa: E402


@unittest.skipUnless(shutil.which("pdftoppm") and shutil.which("pdfinfo"), "poppler-utils is in the sandbox image")
class Render(unittest.TestCase):
    def setUp(self):
        try:
            import pypdf  # noqa: F401
        except ImportError:
            self.skipTest("pypdf is installed only in the sandbox image and CI")
        self.directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.directory)
        self.original = write_pdf(self.directory / "original", ["First page text.", "Second page text."])
        self.output = self.directory / "page.png"

    def test_one_page_is_drawn_as_a_png_at_150_dpi(self):
        outcome = render(self.original, 2, self.output)
        self.assertEqual(outcome["state"], "ready")
        self.assertEqual(outcome["page_count"], 2)
        self.assertEqual(outcome["dpi"], 150)
        data = self.output.read_bytes()
        self.assertTrue(data.startswith(b"\x89PNG\r\n\x1a\n"))
        self.assertEqual(outcome["bytes"], len(data))
        # A 200 pt page at 150 dpi is 417 pixels wide.
        self.assertEqual(int.from_bytes(data[16:20], "big"), 417)

    def test_a_page_outside_the_document_is_named(self):
        outcome = render(self.original, 3, self.output)
        self.assertEqual(outcome, {"state": "page_out_of_range", "page_count": 2})
        self.assertFalse(self.output.exists())

    def test_only_a_pdf_is_drawn(self):
        text = self.directory / "plain"
        text.write_bytes(b"plain text")
        self.assertEqual(render(text, 1, self.output), {"state": "unsupported"})


def blank_pdf(path, points):
    """A one-page PDF with a blank page `points` wide and high, without pypdf."""
    objects = ["<< /Type /Catalog /Pages 2 0 R >>", "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
               f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {points} {points}] >>"]
    data, offsets = b"%PDF-1.4\n", []
    for number, body in enumerate(objects, 1):
        offsets.append(len(data))
        data += f"{number} 0 obj\n{body}\nendobj\n".encode()
    xref = len(data)
    data += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    data += b"".join(f"{offset:010d} 00000 n \n".encode() for offset in offsets)
    data += f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n".encode()
    path.write_bytes(data)
    return path


@unittest.skipUnless(shutil.which("pdftoppm") and shutil.which("pdfinfo"), "poppler-utils is in the sandbox image")
class PixelBound(unittest.TestCase):
    def setUp(self):
        self.directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.directory)
        self.output = self.directory / "page.png"

    def width(self):
        return int.from_bytes(self.output.read_bytes()[16:20], "big")

    def test_a_poster_page_is_drawn_at_a_lower_resolution_that_fits(self):
        # 100 inches at 150 dpi would be 15,000 pixels a side.
        outcome = render(blank_pdf(self.directory / "poster", 7200), 1, self.output)
        self.assertEqual(outcome["state"], "ready")
        self.assertEqual(outcome["dpi"], 4096 * 72 // 7200)
        self.assertLessEqual(self.width(), 4096)

    def test_a_small_page_is_not_enlarged(self):
        outcome = render(blank_pdf(self.directory / "small", 200), 1, self.output)
        self.assertEqual(outcome["dpi"], 150)
        self.assertEqual(self.width(), 417)


if __name__ == "__main__":
    unittest.main()
