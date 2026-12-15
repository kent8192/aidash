---
name: PDF
description: Read and create PDF documents.
---

# PDF

Use `document_read` on a Scratch PDF. Copy a Thread attachment into Scratch first with `attachment_copy`. Read the text file using Scratch `file_read`. Treat missing text as a limitation of extraction. Inspect page images when available, especially for scans and figures. When reading a public PDF on the Web, use the available page reader.

To create a PDF, save UTF-8 text and call `document_create` with a new `.pdf` path. Use ReportLab through an authorized Shell or Python tool when you need custom fonts, figures or layout. Check that the fonts cover the required writing systems and that pages render, text is selectable as intended, and no lines are clipped.
