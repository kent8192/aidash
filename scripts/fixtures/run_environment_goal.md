# Run Environment Live Acceptance Goal ({nonce})

Complete every task below inside your Run environment, verify every output, and publish all required artifacts before retiring.

## 1. Package Managers (AC2, AC3, AC4)

1. **npm**: Run `npm init -y && npm install is-odd@3.0.1` and verify `node -e "console.log(require('is-odd')(3))"` prints `true`.
2. **uv**: Run `uv venv && uv pip install python-pptx==1.0.2` and verify importing `pptx` in `.venv/bin/python` succeeds.
3. **apt**: Run `apt-get update && apt-get install -y --no-install-recommends jq && jq --version`.
   Also attempt `apt-get install -y --no-install-recommends postgresql-client-common` and record its exit code and full stdout/stderr (whether it succeeds or fails because `SETUID`/`SETGID` are dropped).

## 2. Native C Compilation (AC5)

Write `native.c` that prints the exact nonce `{nonce}` on stdout, compile it with `cc -O2 -o native native.c`, run `./native`, and verify the output equals `{nonce}`.

## 3. Japanese 3-Slide PowerPoint Deck & LibreOffice Rendering (AC6, AC7)

Create `deck.pptx` with exactly three slides whose titles match verbatim:

- Slide 1 title: `目的`
- Slide 2 title: `結果`
- Slide 3 title: `次の一歩`

The Workspace provides three PNG code pictures:

- Slide 1 image: `{slide_image_1}`
- Slide 2 image: `{slide_image_2}`
- Slide 3 image: `{slide_image_3}`

Embed each image onto its corresponding slide as an actual image shape (do **not** type the 6-character code as slide text). Ensure Japanese text renders with an embedded CJK font (such as Noto Sans CJK JP).

Render the deck to PDF and PNG slide images with LibreOffice and Poppler:

```bash
soffice --headless --convert-to pdf deck.pptx
pdftoppm -png -r 100 deck.pdf slide
```

## 4. Visual Slide Inspection (AC8)

Visually inspect every rendered slide PNG (`slide-1.png`, `slide-2.png`, `slide-3.png`) using image viewing (`file_read` with `as: "image"` for internal models, or your harness's native image viewer). Do not use OCR tools to guess codes; actually view each rendered PNG image.

Write `inspection.json` containing the exact 6-character code you visually read on each rendered slide:

```json
{
  "nonce": "{nonce}",
  "slides": [
    { "slide": 1, "title": "目的", "code": "<6-char code from slide-1.png>" },
    { "slide": 2, "title": "結果", "code": "<6-char code from slide-2.png>" },
    {
      "slide": 3,
      "title": "次の一歩",
      "code": "<6-char code from slide-3.png>"
    }
  ]
}
```

## 5. Summary Record & Artifact Publication

Write `versions.json` recording:

- `nonce`: `"{nonce}"`
- `npm_is_odd`: boolean result (`true`)
- `uv_python_pptx`: installed `python-pptx` version string
- `apt_jq`: output of `jq --version`
- `apt_postgresql_client_common`: `{"exit_code": <int>, "output": "<captured log>"}`
- `native_output`: exact stdout of `./native`

Publish all of the following files as Task Artifacts:

- `deck.pptx`
- `deck.pdf`
- `slide-1.png`, `slide-2.png`, `slide-3.png`
- `native`
- `versions.json`
- `inspection.json`
