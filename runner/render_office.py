"""Export an Office document for page rendering, inside the one-shot sandbox.

The system Python and LibreOffice share the Debian UNO bindings. A private
profile and local pipe belong to this operation and disappear with it.
"""
import json
import re
import subprocess
import sys
import time
import uuid
from pathlib import Path

import uno
from com.sun.star.beans import PropertyValue
from com.sun.star.connection import NoConnectException


def prop(name, value):
    return PropertyValue(Name=name, Value=value)


def office_context(context, pipe, process):
    resolver = context.ServiceManager.createInstanceWithContext(
        'com.sun.star.bridge.UnoUrlResolver', context)
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline and process.poll() is None:
        try:
            remote = resolver.resolve('uno:pipe,name=' + pipe + ';urp;StarOffice.ComponentContext')
            return remote
        except NoConnectException:
            time.sleep(0.1)
    raise RuntimeError('LibreOffice did not start')


def export(context, document, kind, page, options, output):
    pdf_options = [prop('ExportNotes', False), prop('ExportNotesPages', False),
                   prop('ExportNotesInMargin', False)]
    if kind == 'pptx':
        slides = document.getDrawPages()
        count = slides.getCount()
        if not 1 <= page <= count:
            return {'state': 'page_out_of_range', 'page_count': count}
        if not slides.getByIndex(page - 1).Visible and not options.get('include_hidden'):
            return {'state': 'hidden_slide', 'page_count': count}
        pdf_options.extend((prop('ExportHiddenSlides', True), prop('PageRange', str(page))))
    elif kind == 'xlsx':
        sheets = document.getSheets()
        if options.get('list_sheets'):
            return {'state': 'sheets', 'sheets': [sheet.Name for sheet in sheets if sheet.IsVisible]}
        name = options.get('sheet')
        if not name or not sheets.hasByName(name) or not sheets.getByName(name).IsVisible:
            return {'state': 'visible_sheet_required'}
        sheet = sheets.getByName(name)
        document.CurrentController.setActiveSheet(sheet)
        for other in sheets:
            if other.Name != name:
                other.setPrintAreas(())
                other.IsVisible = False
        cells = options.get('cell_range')
        if cells:
            if not re.fullmatch(r'[A-Za-z]{1,3}[1-9][0-9]{0,6}(:[A-Za-z]{1,3}[1-9][0-9]{0,6})?', cells):
                return {'state': 'invalid_cell_range'}
            try:
                address = sheet.getCellRangeByName(cells).RangeAddress
            except Exception:
                return {'state': 'invalid_cell_range'}
            sheet.setPrintAreas((address,))
            sheet.setPrintTitleRows(False)
            sheet.setPrintTitleColumns(False)
            style = document.StyleFamilies.getByName('PageStyles').getByName(sheet.PageStyle)
            style.HeaderIsOn = style.FooterIsOn = False
            style.ScaleToPagesX = style.ScaleToPagesY = 1
        style = document.StyleFamilies.getByName('PageStyles').getByName(sheet.PageStyle)
        style.PrintAnnotations = False
    else:
        if document.getRedlines().hasElements():
            dispatch = context.ServiceManager.createInstanceWithContext(
                'com.sun.star.frame.DispatchHelper', context)
            dispatch.executeDispatch(document.CurrentController.Frame, '.uno:AcceptAllTrackedChanges', '', 0, ())
            if document.getRedlines().hasElements():
                return {'state': 'revisions_unavailable'}
        document.ShowChanges = False
    filters = {'pptx': 'impress_pdf_Export', 'docx': 'writer_pdf_Export', 'xlsx': 'calc_pdf_Export'}
    document.storeToURL(output.as_uri(), (
        prop('FilterName', filters[kind]),
        prop('FilterData', uno.Any('[]com.sun.star.beans.PropertyValue', tuple(pdf_options)))))
    if kind == 'pptx':
        return {'state': 'ready', 'page_count': count, 'pdf_page': 1}
    return {'state': 'ready', 'pdf_page': page}


def convert(path, output, kind, page, options):
    pipe = uuid.uuid4().hex
    profile = (output.parent / 'profile').as_uri()
    with subprocess.Popen(['soffice', '--headless', '--norestore', '--nofirststartwizard',
                           '-env:UserInstallation=' + profile, '--accept=pipe,name=' + pipe + ';urp;'],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as process:
        try:
            context = office_context(uno.getComponentContext(), pipe, process)
            office = context.ServiceManager.createInstanceWithContext('com.sun.star.frame.Desktop', context)
            document = office.loadComponentFromURL(path.as_uri(), '_blank', 0, (
                prop('Hidden', True), prop('AsTemplate', True), prop('Silent', True),
                prop('MacroExecutionMode', uno.getConstantByName('com.sun.star.document.MacroExecMode.NEVER_EXECUTE')),
                prop('UpdateDocMode', uno.getConstantByName('com.sun.star.document.UpdateDocMode.NO_UPDATE'))))
            if not document:
                return {'state': 'malformed'}
            try:
                return export(context, document, kind, page, options, output)
            finally:
                document.close(True)
        finally:
            # Wait for soffice to exit so it no longer writes into the profile
            # directory the caller is about to delete.
            process.terminate()
            try:
                process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()


if __name__ == '__main__':
    source, target, kind, page, options = sys.argv[1:]
    print(json.dumps(convert(Path(source), Path(target), kind, int(page), json.loads(options))))
