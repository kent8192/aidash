"""Offline document conversion in the Run's Execution Pod.

Creation takes user data from Scratch Space. Text extraction shares the Runner's
PDF and Office parsers. Both write a new Scratch file without overwriting one.
"""
import argparse
import csv
import json
import os
from pathlib import Path
import sys
from tempfile import TemporaryDirectory
from xml.sax.saxutils import escape


def word(source, output):
    from docx import Document

    document = Document()
    with source.open(encoding='utf-8-sig') as text:
        title = text.readline().strip()
        if title:
            document.add_heading(title, 0)
        for line in text:
            document.add_paragraph(line.rstrip('\r\n'))
    document.save(output)


def excel(source, output):
    from openpyxl import Workbook
    from openpyxl.cell import WriteOnlyCell

    csv.field_size_limit(sys.maxsize)
    book = Workbook(write_only=True)
    sheet = book.create_sheet('Data')
    with source.open(encoding='utf-8-sig', newline='') as text:
        for row in csv.reader(text):
            cells = []
            for value in row:
                cell = WriteOnlyCell(sheet, value=value)
                # CSV data stays literal, including values that begin with '='.
                if cell.value != value:
                    raise ValueError('A CSV field does not fit in an Excel cell.')
                cell.data_type = 's'
                cells.append(cell)
            sheet.append(cells)
    book.save(output)


def powerpoint(source, output):
    from pptx import Presentation

    deck = Presentation()
    slide = None
    with source.open(encoding='utf-8-sig') as text:
        for line in text:
            line = line.strip()
            if not line:
                slide = None
            elif slide is None:
                slide = deck.slides.add_slide(deck.slide_layouts[1])
                slide.shapes.title.text = line
                body = slide.placeholders[1].text_frame
            else:
                paragraph = body.paragraphs[0] if not body.text else body.add_paragraph()
                paragraph.text = line
    if not deck.slides:
        raise ValueError('A presentation needs at least one slide title.')
    deck.save(output)


def pdf(source, output):
    from reportlab.lib.styles import getSampleStyleSheet
    from reportlab.pdfbase import pdfmetrics
    from reportlab.pdfbase.ttfonts import TTFont
    from reportlab.platypus import Paragraph, SimpleDocTemplate, Spacer

    styles = getSampleStyleSheet()
    font = Path('/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf')
    if font.exists():
        pdfmetrics.registerFont(TTFont('DejaVuSans', str(font)))
        for style in (styles['Title'], styles['BodyText']):
            style.fontName = 'DejaVuSans'
    with source.open(encoding='utf-8-sig') as text:
        title = text.readline().strip()
        story = [Paragraph(escape(title), styles['Title'])] if title else []
        for line in text:
            line = line.strip()
            story.append(Paragraph(escape(line), styles['BodyText']) if line else Spacer(1, 8))
    SimpleDocTemplate(str(output), title=title).build(story or [Spacer(1, 8)])


FORMATS = {'.docx': word, '.xlsx': excel, '.pptx': powerpoint, '.pdf': pdf}


def convert(root, directory, action, source_name, output_name, *, isolated=False):
    source = (directory / source_name).resolve(strict=True)
    target = directory / output_name
    parent = target.parent.resolve(strict=True)
    permitted = source == Path('/references/original') if isolated else source.is_relative_to(root)
    if not permitted or not parent.is_relative_to(root) or not source.is_file():
        raise ValueError('Paths must resolve to a regular input file and output directory in Scratch Space.')
    target = parent / target.name
    if target.exists() or target.is_symlink():
        raise ValueError('Use a new output path. The specified file already exists.')

    # Publish only a completed file. link refuses a concurrent creator as well.
    with TemporaryDirectory(prefix='.aidash-document-', dir=parent) as temporary:
        staged = Path(temporary) / target.name
        if action == 'read':
            if target.suffix.lower() != '.txt':
                raise ValueError('Extracted text needs a .txt output path.')
            # Under python -I, import only from the image, never the working directory.
            sys.path.insert(0, str(Path(__file__).resolve().parent))
            import extract

            state = extract.extract(source, staged, bound_archive=True)
            if state not in ('ready', 'non_extractable') or not staged.exists():
                raise ValueError(f'Document extraction returned {state}.')
        else:
            create = FORMATS.get(target.suffix.lower())
            if create is None:
                raise ValueError('Expected a .docx, .xlsx, .pptx, or .pdf output path.')
            create(source, staged)
            state = 'ready'
        os.link(staged, target)
    return {'state': state, 'path': target.relative_to(root).as_posix(), 'bytes': target.stat().st_size}


def main(root=Path('/work')):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=('read', 'create'))
    parser.add_argument('source')
    parser.add_argument('output')
    args = parser.parse_args()
    try:
        scratch = root.resolve()
        result = convert(scratch, scratch, args.action, args.source, args.output,
                         isolated=os.environ.get('AIDASH_ISOLATED_DOCUMENT') == '1')
    except Exception as error:
        parser.exit(1, f'{error}\n')
    print(json.dumps(result, ensure_ascii=False))


if __name__ == '__main__':
    main()
