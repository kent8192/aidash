"""Read a page, slide or worksheet selection in a one-shot Runner sandbox.

Poppler reads PDF directly. Office inputs are first exported to a temporary
PDF by LibreOffice. The original mount is read-only.
"""
import base64
import json
import re
import signal
import subprocess
import sys
import os
import tempfile
import zipfile
from xml.etree import ElementTree
from pathlib import Path

ORIGINAL = Path('/references/original')
OUTPUT = Path('/work/page.png')
# A page image is drawn at this resolution (#1168 decision 8): legible for a
# vision model, and a letter page stays near 1275 x 1650 pixels.
DPI = 150
# One page may take this long, as in extract.py; it protects the operation
# from one pathological page.
PAGE_SECONDS = 30
# The longest side of a drawn page, in pixels. A page larger than about
# 27 inches (a poster or a plan sheet) at 150 dpi would draw an image whose
# decoded pixels pass the Runner's memory, so such a page is drawn at a lower
# resolution that fits; a book page is drawn at 150 dpi as before.
PIXELS = 4096


def page_count(path, timeout):
    """The number of pages poppler reads in this PDF, or None when it cannot."""
    result = subprocess.run(['pdfinfo', str(path)], capture_output=True, timeout=timeout, check=False)
    match = re.search(rb'^Pages:\s+(\d+)\s*$', result.stdout, re.MULTILINE)
    return int(match[1]) if result.returncode == 0 and match else None


def page_points(path, page, timeout):
    """The longer side of `page` in points (1/72 inch), or None when poppler
    does not say."""
    result = subprocess.run(['pdfinfo', '-f', str(page), '-l', str(page), str(path)],
                            capture_output=True, timeout=timeout, check=False)
    match = re.search(rb'^Page\s+\d+\s+size:\s+([\d.]+)\s+x\s+([\d.]+)', result.stdout, re.MULTILINE)
    return max(float(match[1]), float(match[2])) if result.returncode == 0 and match else None


def resolution(points):
    """150 dpi, or less for a page whose longer side would pass PIXELS."""
    if not points:
        return DPI
    return max(1, min(DPI, int(PIXELS * 72 / points)))


OFFICE_TYPES = {
    'application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml': ('docx', '/word/document.xml'),
    'application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml': ('pptx', '/ppt/presentation.xml'),
    'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml': ('xlsx', '/xl/workbook.xml'),
}


def render(path, page, output=OUTPUT, options=None, text_only=False):
    options = options or {}
    with path.open('rb') as file:
        magic = file.read(8)
    if magic.startswith(b'%PDF-'):
        if options:
            return {'state': 'invalid_selector'}
        return render_pdf(path, page, output, text_only)
    if not magic.startswith(b'PK'):
        return {'state': 'unsupported'}
    with zipfile.ZipFile(path) as archive:
        try:
            info = archive.getinfo('[Content_Types].xml')
        except KeyError:
            return {'state': 'unsupported'}
        if info.file_size > 4 * 1024 * 1024:
            return {'state': 'unsupported'}
        types = ElementTree.fromstring(archive.read(info))
        kinds = [entry[0] for part in types
                 if (entry := OFFICE_TYPES.get(part.get('ContentType'))) and part.get('PartName') == entry[1]]
    if len(kinds) != 1:
        return {'state': 'unsupported'}
    kind = kinds[0]
    if ((kind != 'xlsx' and (options.get('sheet') or options.get('cell_range') or options.get('list_sheets')))
            or (kind != 'pptx' and options.get('include_hidden'))):
        return {'state': 'invalid_selector'}
    with tempfile.TemporaryDirectory() as folder:
        root = Path(folder)
        original = root / ('document.' + kind)
        original.symlink_to(path.resolve())
        pdf = root / 'document.pdf'
        helper = Path(__file__).with_name('render_office.py')
        with subprocess.Popen(['/usr/bin/python3', '-I', str(helper), str(original), str(pdf),
                               kind, str(page), json.dumps(options)], stdout=subprocess.PIPE,
                              env={**os.environ, 'HOME': folder}, start_new_session=True) as process:
            try:
                stdout, _ = process.communicate(timeout=90)
            except subprocess.TimeoutExpired:
                os.killpg(process.pid, signal.SIGKILL)
                return {'state': 'office_timeout'}
            if process.returncode:
                return {'state': 'malformed'}
        exported = json.loads(stdout)
        if exported['state'] != 'ready':
            return exported
        image = render_pdf(pdf, exported['pdf_page'], output, text_only, info_seconds=10)
        if 'page_count' in exported:
            image['page_count'] = exported['page_count']
        return image


def render_pdf(path, page, output, text_only, info_seconds=PAGE_SECONDS):
    pages = page_count(path, info_seconds)
    if pages is None:
        return {'state': 'malformed'}
    if not 1 <= page <= pages:
        return {'state': 'page_out_of_range', 'page_count': pages}
    if text_only:
        # Keep the tool summary below the Runner's stdout budget. pdftotext
        # writes the full page to disk, so a large text layer stays off stdout.
        with tempfile.TemporaryFile() as extracted:
            result = subprocess.run(['pdftotext', '-f', str(page), '-l', str(page), '-layout',
                                     str(path), '-'], stdout=extracted, stderr=subprocess.DEVNULL,
                                    timeout=PAGE_SECONDS)
            if result.returncode:
                return {'state': 'malformed'}
            extracted.seek(0)
            raw = extracted.read(4097)
        # Ignore an incomplete UTF-8 code point at the size boundary.
        text = raw[:4096].decode('utf-8', errors='ignore')
        return {'state': 'text', 'page_count': pages, 'text': text.strip(),
                'truncated': len(raw) > 4096}
    stem = output.with_suffix('')
    dpi = resolution(page_points(path, page, info_seconds))
    try:
        result = subprocess.run(['pdftoppm', '-f', str(page), '-l', str(page), '-r', str(dpi), '-png',
                                 '-singlefile', str(path), str(stem)],
                                capture_output=True, timeout=PAGE_SECONDS, check=False)
    except subprocess.TimeoutExpired:
        output.unlink(missing_ok=True)
        return {'state': 'page_timeout', 'page_count': pages, 'seconds': PAGE_SECONDS}
    if result.returncode != 0 or not output.exists():
        output.unlink(missing_ok=True)
        return {'state': 'malformed', 'page_count': pages}
    return {'state': 'ready', 'output': output.name, 'bytes': output.stat().st_size,
            'page_count': pages, 'dpi': dpi, 'media_type': 'image/png'}


if __name__ == '__main__':
    try:
        page = int(sys.argv[1])
        options = json.loads(base64.urlsafe_b64decode(sys.argv[2] + '===')) if len(sys.argv) > 2 else {}
        outcome = render(ORIGINAL, page, options=options.get('visual'), text_only=options.get('text_only', False))
    except subprocess.TimeoutExpired:
        outcome = {'state': 'page_timeout'}
    except Exception:
        outcome = {'state': 'malformed'}
    print(json.dumps(outcome))
