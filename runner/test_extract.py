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



if __name__ == "__main__":
    unittest.main()
