---
name: Word
description: Read and create Word documents.
---

# Word

Use `document_read` to extract a DOCX into a UTF-8 text file in Scratch Space. Copy an authorized Thread attachment with `attachment_copy` first and pass the returned Scratch path. Read the resulting text with `file_read` in Scratch scope. Extraction can omit layout, images, or content without a text representation.

For a new document, save a UTF-8 source in Scratch Space and call `document_create` with that source and a new `.docx` path. The source is plain text, with its first line used as the title. For richer formatting, use the Runner's python-docx through an authorized Shell or Python tool. Use a clear heading hierarchy, meaningful link text, and real lists and tables. Check the generated document before attaching it to the Thread or publishing it to a Drive.
