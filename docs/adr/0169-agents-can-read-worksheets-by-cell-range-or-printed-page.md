# Agents can read worksheets by cell range or printed page

An Agent reading a workbook can select a named sheet and cell range, such as `Sales!B2:H20`, or a named sheet and printed page number. A range lets the Agent inspect a chart or formatted table found through cell search. A printed page preserves the workbook author's layout for documents such as quotations, where the same cells can span several pages.

The initial document formats for visual reading are PDF, PowerPoint (`.pptx`), Word (`.docx`) and Excel (`.xlsx`). An Agent can select a location in a Thread Attachment, Drive File, Reference file or Reference Document. When the request names a location, the Agent opens it directly. Otherwise it can use extracted text to locate relevant material or inspect image-only pages in sequence within the Run budget. A partial search reports the portion actually examined.

PowerPoint slide numbers follow the deck's editing order, including hidden slides. The Agent skips hidden slides during a search and opens one only when the user explicitly requests it. Slide images show the slide canvas without speaker notes or comments.

Word images show the document with revisions applied and review markup hidden. Worksheet images show visible cells and charts. Comments and hidden worksheets are outside the visual representation.

A model with text input alone can answer from extracted text. It identifies any requested visual detail it could not verify, such as which series is the blue line. For an image-only page with no readable text, it tells the user that reading the page requires a model with image input.
