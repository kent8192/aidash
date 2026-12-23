---
name: PowerPoint
description: Read and create PowerPoint presentations.
---

# PowerPoint

Copy a Thread attachment with `attachment_copy` when needed, then use `document_read` on the Scratch PPTX and inspect the extracted slide text with `file_read`. Review the original when layout, graphics or presentation order matters.

For a new presentation, save UTF-8 source with a blank line between slides. The first line of each slide is its title. Pass the source to `document_create` with a new `.pptx` output. Use python-pptx through an authorized Shell or Python tool for images, layout, charts, or speaker notes. Give each slide one job and check title legibility, text overflow, and reading order before sharing.
