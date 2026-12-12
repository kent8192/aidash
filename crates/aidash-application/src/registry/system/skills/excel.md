---
name: Excel
description: Read and create Excel workbooks.
---

# Excel

Use `document_read` on an XLSX in Scratch Space. Copy an authorized Thread attachment with `attachment_copy` first. Read the extracted sheet text with Scratch `file_read`. Extraction does not refresh Excel calculations.

For a new workbook, save UTF-8 CSV in Scratch Space and call `document_create` with a new `.xlsx` output. CSV values are stored literally. Use openpyxl through an authorized Shell or Python tool when you need typed columns, formulas, multiple sheets, or charts. Preserve identifiers with leading zeros, label units, check row counts and totals, and open the output before sharing it.
