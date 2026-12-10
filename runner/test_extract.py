"""Extraction writes text page by page to a file and names every page it could not read (#1168)."""
import importlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
import zipfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))


def text_page(text):
    """One page whose content stream draws this text with a standard font."""
    from pypdf.generic import DecodedStreamObject, DictionaryObject, NameObject
    stream = DecodedStreamObject()
    stream.set_data(f"BT /F1 12 Tf 10 100 Td ({text}) Tj ET".encode())
    font = DictionaryObject({NameObject("/Type"): NameObject("/Font"),
                             NameObject("/Subtype"): NameObject("/Type1"),
                             NameObject("/BaseFont"): NameObject("/Helvetica")})
    return stream, font


def write_pdf(path, pages, padding=0):
    """A PDF of `pages` (text or None for a blank page). With `padding`, each
    page also draws its own grey image of about that many bytes, as a scanned
    book does, so the reader resolves every page's image."""
    from pypdf import PdfWriter
    from pypdf.generic import (DecodedStreamObject, DictionaryObject, NameObject,
                               NumberObject)
    writer = PdfWriter()
    font = None
    for text in pages:
        page = writer.add_blank_page(width=200, height=200)
        resources = DictionaryObject()
        content = ""
        if text:
            stream, font = text_page(text) if font is None else (text_page(text)[0], font)
            content += stream.get_data().decode()
            resources[NameObject("/Font")] = DictionaryObject({NameObject("/F1"): font})
        if padding:
            width = 1024
            image = DecodedStreamObject()
            image.set_data(os.urandom(width * max(1, padding // width)))
            image.update({NameObject("/Type"): NameObject("/XObject"),
                          NameObject("/Subtype"): NameObject("/Image"),
                          NameObject("/Width"): NumberObject(width),
                          NameObject("/Height"): NumberObject(max(1, padding // width)),
                          NameObject("/ColorSpace"): NameObject("/DeviceGray"),
                          NameObject("/BitsPerComponent"): NumberObject(8)})
            resources[NameObject("/XObject")] = DictionaryObject({NameObject("/Im1"): writer._add_object(image)})
            content += " q 200 0 0 200 0 0 cm /Im1 Do Q"
        if content:
            stream = DecodedStreamObject()
            stream.set_data(content.encode())
            page[NameObject("/Contents")] = writer._add_object(stream)
            page[NameObject("/Resources")] = resources
    with path.open("wb") as handle:
        writer.write(handle)
    return path


class Extraction(unittest.TestCase):
    def setUp(self):
        try:
            import pypdf  # noqa: F401
        except ImportError:
            self.skipTest("pypdf is installed only in the sandbox image and CI")
        sys.modules.pop("extract", None)
        self.extract = importlib.import_module("extract")
        self.directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.directory)
        self.output = self.directory / "extracted.txt"

    def pdf(self, pages, padding=0):
        return write_pdf(self.directory / "original.pdf", pages, padding)

    def segments(self):
        return self.output.read_text(encoding="utf-8").split("\f")

    def test_a_page_without_text_is_marked_and_listed(self):
        body = "This page carries a readable text layer."
        state = self.extract.extract(self.pdf([body, None, body, "12"]), self.output)
        segments = self.segments()
        self.assertEqual(state, "ready")
        self.assertEqual(self.extract.page_count, 4)
        self.assertEqual(self.extract.pages_without_text, [2, 4])
        self.assertEqual(len(segments), 4)
        self.assertTrue(segments[0].startswith("[Page 1]\n"))
        self.assertTrue(segments[1].startswith("[Page 2: no text]"))
        self.assertTrue(segments[3].startswith("[Page 4: no text]"))

    def test_a_scan_is_not_extractable_but_every_page_is_marked(self):
        state = self.extract.extract(self.pdf([None, None]), self.output)
        self.assertEqual(state, "non_extractable")
        self.assertEqual(self.extract.pages_without_text, [1, 2])
        self.assertEqual(len(self.segments()), 2)
        self.assertEqual(self.extract.summary(state)["output"], "extracted.txt")

    def test_a_600_page_book_of_a_few_megabytes_is_extracted_whole(self):
        # Arrange: 600 pages, each with text and 4 KiB of unused stream data.
        pages = [f"Page body number {number} with enough words to count." for number in range(1, 601)]
        original = self.pdf(pages, padding=4096)
        self.assertGreater(original.stat().st_size, 2 * 1048576)

        # Act
        state = self.extract.extract(original, self.output)

        # Assert: every page is in its own slot, none was cut or skipped.
        segments = self.segments()
        self.assertEqual(state, "ready")
        self.assertEqual(self.extract.page_count, 600)
        self.assertEqual(len(segments), 600)
        self.assertIn("Page body number 600", segments[599])
        self.assertEqual(self.extract.skipped_pages, [])
        self.assertEqual(self.extract.summary(state)["bytes"], self.output.stat().st_size)

    def test_a_page_over_its_time_is_skipped_even_where_pypdf_catches_errors(self):
        class Page:
            def __init__(self, slow):
                self.slow = slow

            def extract_text(self, **_):
                # pypdf catches Exception inside its own text extraction.
                try:
                    if self.slow:
                        time.sleep(5)
                except Exception:
                    return "swallowed"
                return "Readable text on a page that renders quickly."

        class Reader:
            pages = [Page(False), Page(True), Page(False)]

        self.extract.PAGE_SECONDS = 0.2
        writer = self.extract.Writer(self.output)
        texts = [self.extract.page_text(Reader, index) for index in range(3)]
        writer.close()
        self.assertIsNotNone(texts[0])
        self.assertIsNone(texts[1])
        self.assertIsNotNone(texts[2])
        # The operation's remaining budget shortens a page's own time.
        self.extract.PAGE_SECONDS = 30
        started = time.monotonic()
        self.assertIsNone(self.extract.page_text(Reader, 1, 0.2))
        self.assertLess(time.monotonic() - started, 2)

    def test_pages_left_when_the_operation_budget_ends_are_skipped_by_number(self):
        state = self.extract.extract(self.pdf(["Readable text on the only page."] * 3), self.output, budget=0)
        self.assertEqual(state, "non_extractable")
        self.assertEqual(self.extract.skipped_pages, [1, 2, 3])
        self.assertEqual(len(self.segments()), 3)
        self.assertIn("skipped", self.segments()[2])

    def test_a_docx_and_a_pptx_are_extracted(self):
        docx = self.directory / "letter.docx"
        with zipfile.ZipFile(docx, "w") as archive:
            archive.writestr("[Content_Types].xml", "<Types/>")
            archive.writestr("word/document.xml",
                             '<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>Hello</w:t></w:r></w:p>'
                             '<w:p><w:r><w:t>world &amp; more</w:t></w:r></w:p></w:body></w:document>')
        self.assertEqual(self.extract.extract(docx, self.output), "ready")
        self.assertIn("Hello\nworld & more", self.output.read_text())

        sys.modules.pop("extract", None)
        self.extract = importlib.import_module("extract")
        pptx = self.directory / "deck.pptx"
        with zipfile.ZipFile(pptx, "w") as archive:
            archive.writestr("ppt/presentation.xml", '<p:presentation xmlns:p="p" xmlns:r="r"><p:sldIdLst>' +
                             ''.join(f'<p:sldId r:id="r{n}"/>' for n in (1, 2, 10)) +
                             '</p:sldIdLst></p:presentation>')
            archive.writestr("ppt/_rels/presentation.xml.rels", '<Relationships>' +
                             ''.join(f'<Relationship Type="rel/slide" Id="r{n}" Target="slides/slide{n}.xml"/>'
                                     for n in (2, 10, 1)) + '</Relationships>')
            for number in (2, 10, 1):
                archive.writestr(f"ppt/slides/slide{number}.xml",
                                 f"<p:sld xmlns:p='p' xmlns:a='a'><a:p><a:r><a:t>Slide text {number}</a:t></a:r></a:p></p:sld>")
        self.assertEqual(self.extract.extract(pptx, self.output), "ready")
        segments = self.segments()
        self.assertEqual(self.extract.page_count, 3)
        self.assertIn("Slide text 1", segments[0])
        self.assertIn("Slide text 10", segments[2])

    def test_an_office_part_that_declares_entities_is_refused_not_expanded(self):
        docx = self.directory / "bomb.docx"
        with zipfile.ZipFile(docx, "w") as archive:
            archive.writestr("word/document.xml",
                             '<?xml version="1.0"?><!DOCTYPE d [<!ENTITY a "aaaaaaaaaa">'
                             '<!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;">]>'
                             '<w:document xmlns:w="w"><w:p><w:r><w:t>&b;</w:t></w:r></w:p></w:document>')
        with self.assertRaises(self.extract.UnsafeXml):
            self.extract.extract(docx, self.output)
        self.assertNotIn("aaaa", self.output.read_text())

    def test_a_workbook_is_extracted_cell_by_cell(self):
        import openpyxl
        workbook = openpyxl.Workbook()
        workbook.active.title = "Costs"
        workbook.active["B2"] = 42
        path = self.directory / "book.xlsx"
        workbook.save(path)
        self.assertEqual(self.extract.extract(path, self.output), "ready")
        self.assertIn("[Sheet Costs!B2]\n42\n", self.output.read_text())

    def test_a_form_feed_in_page_text_never_reads_as_a_page_break(self):
        writer = self.extract.Writer(self.output)
        writer.segment("Page 1", "before\fafter")
        writer.cell("Sheet\fA!A1", "x\fy")
        writer.segment("Page 2", "next")
        writer.close()
        segments = self.segments()
        self.assertEqual(len(segments), 2)
        self.assertIn("before\nafter", segments[0])
        self.assertIn("[Sheet\nA!A1]\nx\ny\n", segments[0])

    def test_counting_names_the_pages_so_the_extraction_gets_30_s_each(self):
        original = self.pdf(["Readable text on a page."] * 7)
        self.assertEqual(self.extract.count(original), ("counted", 7))
        plain = self.directory / "plain"
        plain.write_bytes(b"text")
        self.assertEqual(self.extract.count(plain), ("unsupported", None))
        # A workbook gets a unit per sheet and per started MiB of sheet XML.
        workbook = self.directory / "book.xlsx"
        with zipfile.ZipFile(workbook, "w") as archive:
            archive.writestr("xl/workbook.xml", "<workbook/>")
            archive.writestr("xl/worksheets/sheet1.xml", "<sheet/>" + " " * (3 * 1048576))
            archive.writestr("xl/worksheets/sheet2.xml", "<sheet/>")
        self.assertEqual(self.extract.count(workbook), ("counted", 2 + 3))

    def test_top_level_bookmarks_are_written_with_their_pages(self):
        from pypdf import PdfReader, PdfWriter
        original = self.pdf(["Chapter one text here.", "More text on page two.", "Chapter two text here."])
        writer = PdfWriter(clone_from=PdfReader(original))
        first = writer.add_outline_item("Chapter 1", 0)
        writer.add_outline_item("Section 1.1", 1, parent=first)
        writer.add_outline_item("Chapter 2", 2)
        marked = self.directory / "marked.pdf"
        with marked.open("wb") as handle:
            writer.write(handle)
        self.assertEqual(self.extract.extract(marked, self.output), "ready")
        outline = self.directory / "outline.json"
        self.assertEqual(self.extract.write_outline(outline), "outline.json")
        self.assertEqual(json.loads(outline.read_text()),
                         [{"title": "Chapter 1", "page": 1}, {"title": "Chapter 2", "page": 3}])
        self.assertEqual(self.extract.summary("ready", "outline.json")["outline"], "outline.json")

    def test_plain_text_never_reaches_the_parser(self):
        path = self.directory / "plain.md"
        path.write_bytes(b"# plain\n")
        self.assertEqual(self.extract.extract(path, self.output), "unsupported")
        self.assertIsNone(self.extract.summary("unsupported")["output"])


@unittest.skipUnless(os.environ.get("AIDASH_LARGE_PDF"), "set AIDASH_LARGE_PDF=1 to extract a 200 MB PDF")
class LargeExtraction(unittest.TestCase):
    """Run once locally (#1168 decision 25): a 200 MB PDF, with its peak memory recorded."""

    def test_a_200_megabyte_pdf_extracts_in_a_separate_process(self):
        try:
            import pypdf  # noqa: F401
        except ImportError:
            self.skipTest("pypdf is not installed")
        directory = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, directory)
        pages = [f"Large book page {number} with a sentence of readable text." for number in range(1, 601)]
        original = write_pdf(directory / "original.pdf", pages, padding=350 * 1024)
        self.assertGreater(original.stat().st_size, 200 * 1000 * 1000)
        script = ("import json, resource, sys; sys.path.insert(0, sys.argv[1]); import extract; from pathlib import Path;"
                  "state = extract.extract(Path(sys.argv[2]), Path(sys.argv[3]));"
                  "print(json.dumps(dict(extract.summary(state), max_rss=resource.getrusage(resource.RUSAGE_SELF).ru_maxrss)))")
        started = time.monotonic()
        result = subprocess.run([sys.executable, "-c", script, str(Path(__file__).parent), str(original),
                                 str(directory / "extracted.txt")], capture_output=True, check=True)
        summary = json.loads(result.stdout)
        # macOS reports ru_maxrss in bytes, Linux in KiB.
        rss = summary["max_rss"] if sys.platform == "darwin" else summary["max_rss"] * 1024
        print(f"\n200 MB PDF: {original.stat().st_size} bytes, {summary['page_count']} pages, "
              f"{time.monotonic() - started:.1f} s, peak RSS {rss / 1048576:.1f} MiB")
        self.assertEqual(summary["state"], "ready")
        self.assertEqual(summary["page_count"], 600)
        self.assertEqual(summary["skipped_pages"], [])


if __name__ == "__main__":
    unittest.main()
