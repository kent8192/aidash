"""Exercise the same sandbox entry point with real OOXML and Poppler."""
import os
import shutil
import tempfile
import unittest
from pathlib import Path

import render


# CI installs the renderer, so a failed install fails there instead of skipping.
@unittest.skipUnless(os.environ.get('CI') or (shutil.which('soffice') and shutil.which('pdftoppm')),
                     'requires the Office renderer')
class OfficePage(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.output = self.root / 'page.png'

    def test_word_renders_the_requested_page_and_reads_its_text(self):
        from docx import Document
        from docx.oxml import parse_xml
        document = Document()
        document.add_paragraph('First page')
        document.add_page_break()
        paragraph = document.add_paragraph('Second page')
        paragraph._p.append(parse_xml(
            '<w:del xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" '
            'w:id="0" w:author="Author"><w:r><w:delText>Deleted text</w:delText></w:r></w:del>'))
        paragraph._p.append(parse_xml(
            '<w:ins xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" '
            'w:id="1" w:author="Author"><w:r><w:t xml:space="preserve"> accepted</w:t></w:r></w:ins>'))
        original = self.root / 'original'
        document.save(str(original))
        reply = render.render(original, 2, self.output)
        self.assertEqual((reply['state'], reply['page_count']), ('ready', 2))
        self.assertTrue(self.output.read_bytes().startswith(b'\x89PNG'))
        text = render.render(original, 2, self.output, text_only=True)
        self.assertEqual(text['text'], 'Second page accepted')

    def test_slides_keep_edit_order_across_a_hidden_slide(self):
        from pptx import Presentation
        deck = Presentation()
        for title in ('One', 'Two', 'Three'):
            slide = deck.slides.add_slide(deck.slide_layouts[5])
            slide.shapes.title.text = title
            if title == 'Two':
                slide._element.set('show', '0')
        # The XML part names still follow creation order.
        order = deck.slides._sldIdLst
        order.insert(0, order[-1])
        original = self.root / 'slides'
        deck.save(original)
        self.assertEqual(render.render(original, 1, self.output, text_only=True)['text'], 'Three')
        self.assertEqual(render.render(original, 3, self.output), {'state': 'hidden_slide', 'page_count': 3})
        explicit = render.render(original, 3, self.output, {'include_hidden': True}, text_only=True)
        self.assertEqual(explicit['text'], 'Two')

    def test_excel_range_and_print_page_observe_sheet_visibility_and_print_area(self):
        from openpyxl import Workbook
        from openpyxl.chart import BarChart, Reference
        from openpyxl.styles import PatternFill
        book = Workbook()
        book.active.title = 'Other'
        book.active['A1'] = 'Other sheet'
        sheet = book.create_sheet('売上')
        sheet['B2'], sheet['D4'], sheet['F6'] = 'Target', 'Also printed', 'Outside print area'
        sheet['B2'].fill = PatternFill('solid', fgColor='00FF00')
        sheet.print_area = 'B2:D4'
        sheet['J2'], sheet['J3'] = 3, 5
        chart = BarChart()
        chart.title = 'Quarterly totals'
        chart.add_data(Reference(sheet, min_col=10, min_row=2, max_row=3))
        sheet.add_chart(chart, 'B9')
        hidden = book.create_sheet('Hidden')
        hidden.sheet_state = 'hidden'
        original = self.root / 'workbook'
        book.save(original)
        listing = render.render(original, 1, self.output, {'list_sheets': True})
        self.assertEqual(listing, {'state': 'sheets', 'sheets': ['Other', '売上']})
        options = {'sheet': '売上'}
        text = render.render(original, 1, self.output, options, text_only=True)['text']
        self.assertIn('Target', text)
        self.assertIn('Also printed', text)
        self.assertNotIn('Outside', text)
        self.assertNotIn('Other sheet', text)
        options['cell_range'] = 'B2'
        self.assertEqual(render.render(original, 1, self.output, options, text_only=True)['text'], 'Target')
        self.assertEqual(render.render(original, 1, self.output, options)['state'], 'ready')
        chart_range = render.render(original, 1, self.output,
                                    {'sheet': '売上', 'cell_range': 'B9:L25'}, text_only=True)
        self.assertIn('Quarterly totals', chart_range['text'])
        from PIL import Image
        with Image.open(self.output) as image:
            self.assertIn((0, 255, 0), image.convert('RGB').getdata())
        self.assertEqual(render.render(original, 1, self.output, {'sheet': 'Hidden'})['state'], 'visible_sheet_required')
