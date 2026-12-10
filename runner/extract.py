"""Fixed, offline document extraction entrypoint, executed only in gVisor.

The original mount is read-only. We never execute macros, follow external
references, render HTML, recalculate formulas, or claim OCR/format fidelity.

The text goes to a file, one page at a time, so memory does not grow with the
document (#1168 decision 6). Pages are separated by a form feed, and every page
keeps its slot, so page N is always the Nth segment of the file. Standard output
carries only a small summary; the server reads the text file in parts.

Usage: extract.py --count | extract.py [budget_seconds]. `--count` only reports
how many pages, slides or sheets the document has, so the server can give the
extraction 30 s for each (#1168 decision 6). The budget is the time the Runner
allows the extraction, less a margin; pages left when it runs out are recorded
as skipped, by number, like a page over its own time.

A PDF's top-level bookmarks (title and page) go to /work/outline.json, which a
Reference Document's table of contents reads.
"""
import json
import signal
import sys
import time
import zipfile
from pathlib import Path
from posixpath import join, normpath
from xml.etree import ElementTree
from xml.parsers import expat

ORIGINAL = Path('/references/original')
OUTPUT = Path('/work/extracted.txt')
OUTLINE = Path('/work/outline.json')
# ADR 0053: a page with fewer non-whitespace characters than this carries no text.
MINIMUM_PAGE_TEXT = 16
# One page may take this long (#1168 decision 6). A page over it is skipped and
# its number recorded; it protects the operation from one pathological page.
PAGE_SECONDS = 30
# An Office file is a ZIP archive. These bound what its expansion may use of the
# sandbox's memory-backed /tmp and /work (ADR 0146): a file over them is refused
# as `expanded_size_limit` instead of filling the sandbox.
MAXIMUM_ENTRIES = 10000
MAXIMUM_EXPANDED_BYTES = 100 * 1048576
PAGE_BREAK = '\f'
# pypdf keeps every object it resolved, such as a scanned page's image, for the
# reader's life. Opening the reader again after this many pages drops them, so
# memory follows a few pages rather than the whole book.
READER_PAGES = 16

page_count = None
bookmarks = []
pages_without_text = []
skipped_pages = []
written = 0


class PageTimeout(BaseException):
    """Not an Exception: pypdf catches Exception inside text extraction, which
    would swallow the alarm and let the page run on."""


def _alarm(_signum, _frame):
    raise PageTimeout()


def plain(text):
    r"""`text` without page breaks: only the writer puts `\f` between pages, so
    a reader that splits on it finds every page where it starts."""
    return text.replace(PAGE_BREAK, '\n')


class Writer:
    """Appends labelled segments to the output file, flushing as it goes."""

    def __init__(self, path):
        self.file = path.open('w', encoding='utf-8', newline='')
        self.segments = 0

    def segment(self, label, text):
        global written
        value = (PAGE_BREAK if self.segments else '') + f'[{plain(label)}]\n{plain(text)}\n'
        self.file.write(value)
        written += len(value.encode('utf-8'))
        self.segments += 1

    def cell(self, label, text):
        global written
        value = f'[{plain(label)}]\n{plain(text)}\n'
        self.file.write(value)
        written += len(value.encode('utf-8'))

    def close(self):
        self.file.flush()
        self.file.close()


def page_text(reader, index, seconds=None):
    """The text of one page, or None when it took longer than its time: PAGE_SECONDS,
    or less when the operation's budget ends sooner."""
    signal.signal(signal.SIGALRM, _alarm)
    signal.setitimer(signal.ITIMER_REAL, PAGE_SECONDS if seconds is None else min(PAGE_SECONDS, seconds))
    try:
        return reader.pages[index].extract_text(extraction_mode='plain') or ''
    except PageTimeout:
        return None
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)


def extract_pdf(file, writer, deadline):
    global page_count
    from pypdf import PdfReader
    # An open file keeps pypdf from reading the whole document into memory.
    reader = PdfReader(file, strict=True)
    if reader.is_encrypted:
        return 'encrypted'
    page_count = len(reader.pages)
    read_bookmarks(reader)
    for index in range(page_count):
        number = index + 1
        if index and index % READER_PAGES == 0:
            reader = PdfReader(file, strict=True)
        remaining = None if deadline is None else deadline - time.monotonic()
        if remaining is not None and remaining <= 0:
            skipped_pages.append(number)
            writer.segment(f'Page {number}: skipped, the operation ran out of time', '')
            continue
        text = page_text(reader, index, remaining)
        if text is None:
            skipped_pages.append(number)
            writer.segment(f'Page {number}: skipped after {PAGE_SECONDS} s'
                           if remaining is None or remaining >= PAGE_SECONDS
                           else f'Page {number}: skipped, the operation ran out of time', '')
        elif len(''.join(text.split())) < MINIMUM_PAGE_TEXT:
            pages_without_text.append(number)
            writer.segment(f'Page {number}: no text', text)
        else:
            writer.segment(f'Page {number}', text)
    # A scan with no text layer has nothing to read, though every page is named.
    return 'non_extractable' if len(pages_without_text) + len(skipped_pages) == page_count else 'ready'


def read_bookmarks(reader):
    """The PDF's top-level bookmarks with the page each opens, within one page's time."""
    signal.signal(signal.SIGALRM, _alarm)
    signal.setitimer(signal.ITIMER_REAL, PAGE_SECONDS)
    try:
        for item in reader.outline:
            # A nested list holds an item's children; only the top level is read.
            if isinstance(item, list):
                continue
            try:
                page = reader.get_destination_page_number(item)
            except Exception:
                page = None
            bookmarks.append({'title': str(item.title), 'page': None if page is None or page < 0 else page + 1})
    except (PageTimeout, Exception):
        pass
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)


def count(path):
    """The state and the pages, slides or sheets of a document, without its text."""
    with path.open('rb') as file:
        magic = file.read(8)
        if magic.startswith(b'%PDF-'):
            from pypdf import PdfReader
            file.seek(0)
            reader = PdfReader(file, strict=True)
            if reader.is_encrypted:
                return 'encrypted', None
            return 'counted', len(reader.pages)
    if magic.startswith(b'PK'):
        with zipfile.ZipFile(path) as archive:
            entries = archive.infolist()
            if len(entries) > MAXIMUM_ENTRIES or sum(e.file_size for e in entries) > MAXIMUM_EXPANDED_BYTES:
                return 'expanded_size_limit', None
            if any(e.flag_bits & 1 for e in entries):
                return 'encrypted', None
            names = archive.namelist()
            kind = office_kind(archive)
            if kind == 'pptx':
                return 'counted', sum(1 for n in names if n.startswith('ppt/slides/slide') and n.endswith('.xml'))
            # A sheet or document gets 30 s per started MiB of its XML too, the
            # pace the read-only parsers keep, so a large single sheet has time.
            if kind == 'xlsx':
                sheets = [e for e in entries if e.filename.startswith('xl/worksheets/sheet') and e.filename.endswith('.xml')]
                return 'counted', max(1, len(sheets)) + sum(e.file_size for e in sheets) // 1048576
            if kind == 'docx':
                return 'counted', 1 + archive.getinfo('word/document.xml').file_size // 1048576
    return 'unsupported', None


def office_kind(archive):
    names = set(archive.namelist())
    if 'xl/workbook.xml' in names:
        return 'xlsx'
    if 'word/document.xml' in names:
        return 'docx'
    if 'ppt/presentation.xml' in names:
        return 'pptx'
    return None


class UnsafeXml(Exception):
    pass


def _refuse(*_):
    raise UnsafeXml()


def xml_text(archive, name, paragraph):
    """The text runs of one Office XML part, a line per paragraph or row. Office
    parts never declare a DTD; one that does, or that declares an entity, is
    refused rather than expanded."""
    lines, current, inside = [], [], [False]
    parser = expat.ParserCreate(namespace_separator='}')
    parser.StartDoctypeDeclHandler = _refuse
    parser.EntityDeclHandler = _refuse
    parser.ExternalEntityRefHandler = _refuse

    def local(tag):
        return tag.rsplit('}', 1)[-1]

    def start(tag, _attributes):
        tag = local(tag)
        inside[0] = tag == 't'
        if tag == 'tab':
            current.append('\t')

    def end(tag):
        tag = local(tag)
        inside[0] = False
        if tag == paragraph:
            lines.append(''.join(current))
            current.clear()

    def text(data):
        if inside[0]:
            current.append(data)

    parser.StartElementHandler = start
    parser.EndElementHandler = end
    parser.CharacterDataHandler = text
    with archive.open(name) as part:
        while data := part.read(1048576):
            parser.Parse(data, False)
    parser.Parse(b'', True)
    if current:
        lines.append(''.join(current))
    return '\n'.join(lines)


def slide_order(archive):
    """Resolve the editor's slide list through its package relationships."""
    with archive.open('ppt/_rels/presentation.xml.rels') as part:
        links = {element.get('Id'): element.get('Target') for element in ElementTree.parse(part).getroot()
                 if element.get('Type', '').endswith('/slide') and element.get('TargetMode') != 'External'}
    with archive.open('ppt/presentation.xml') as part:
        order = ElementTree.parse(part).getroot().findall('./{*}sldIdLst/{*}sldId')
    for slide in order:
        rid = next(value for key, value in slide.attrib.items() if key.endswith('}id'))
        target = normpath(join('ppt', links[rid])).lstrip('/')
        if not target.startswith('ppt/slides/'):
            raise ValueError('invalid slide relationship')
        yield target


def extract_office(path, writer, *, bound_archive=True):
    global page_count
    with zipfile.ZipFile(path) as archive:
        entries = archive.infolist()
        if bound_archive and (len(entries) > MAXIMUM_ENTRIES or sum(e.file_size for e in entries) > MAXIMUM_EXPANDED_BYTES):
            return 'expanded_size_limit'
        if any(e.flag_bits & 1 for e in entries):
            return 'encrypted'
        kind = office_kind(archive)
        if kind == 'docx':
            writer.segment('Document', xml_text(archive, 'word/document.xml', 'p'))
            return 'ready' if written else 'non_extractable'
        if kind == 'pptx':
            slides = list(slide_order(archive))
            page_count = len(slides)
            for number, name in enumerate(slides, 1):
                with archive.open(name) as part:
                    _, root = next(ElementTree.iterparse(part, events=('start',)))
                if root.get('show') in ('0', 'false'):
                    writer.segment(f'Slide {number}: hidden', '')
                else:
                    writer.segment(f'Slide {number}', xml_text(archive, name, 'p'))
            return 'ready' if slides else 'non_extractable'
        if kind != 'xlsx':
            return 'unsupported'
    import openpyxl
    with path.open('rb') as file:
        workbook = openpyxl.load_workbook(file, read_only=True, data_only=False, keep_links=False)
        try:
            cells = 0
            for sheet in workbook:
                writer.segment(f'Sheet {sheet.title}', '')
                # Ignore declared dimensions, which may be malformed or stale.
                sheet.reset_dimensions()
                for row in sheet.iter_rows():
                    for cell in row:
                        if cell.value is not None:
                            cells += 1
                            writer.cell(f'Sheet {sheet.title}!{cell.coordinate}', str(cell.value))
        finally:
            workbook.close()
    return 'ready' if cells else 'non_extractable'


def extract(path, output=OUTPUT, budget=None, *, bound_archive=True):
    """Extract `path` into `output`; return the extraction state."""
    deadline = None if budget is None else time.monotonic() + budget
    with path.open('rb') as file:
        magic = file.read(8)
        if magic.startswith(b'%PDF-'):
            file.seek(0)
            writer = Writer(output)
            try:
                return extract_pdf(file, writer, deadline)
            finally:
                writer.close()
    if magic.startswith(b'PK'):
        writer = Writer(output)
        try:
            return extract_office(path, writer, bound_archive=bound_archive)
        finally:
            writer.close()
    # Plain text never reaches this parser: Agents read the original.
    return 'unsupported'


def write_outline(path=OUTLINE):
    """Write the bookmarks, if any; return the file name for the summary."""
    if not bookmarks:
        return None
    path.write_text(json.dumps(bookmarks, ensure_ascii=False), encoding='utf-8')
    return path.name


def summary(state, outline=None):
    return {'state': state, 'output': OUTPUT.name if state in ('ready', 'non_extractable') and written else None,
            'bytes': written, 'page_count': page_count, 'pages_without_text': pages_without_text,
            'skipped_pages': skipped_pages, 'outline': outline}


if __name__ == '__main__':
    if sys.argv[1:] == ['--count']:
        try:
            state, units = count(ORIGINAL)
        except Exception:
            state, units = 'malformed', None
        print(json.dumps({'state': state, 'units': units}))
        sys.exit(0)
    budget = int(sys.argv[1]) if len(sys.argv) == 2 else None
    assert budget is None or budget >= 1
    outline = None
    try:
        state = extract(ORIGINAL, OUTPUT, budget)
        outline = write_outline() if state in ('ready', 'non_extractable') else None
    except BaseException:
        state = 'malformed'
        written = 0
        OUTPUT.unlink(missing_ok=True)
    print(json.dumps(summary(state, outline), ensure_ascii=False))
