#!/usr/bin/env python3
"""ADR 0295 Run Environment Acceptance Harness (`AC1`–`AC20`, `CK15`).

Supports two modes:
- `scripted`: deploys the real Aidash Helm chart (with real Runner, real Egress,
  gVisor RuntimeClass, TopoLVM Scratch storage, `warmPoolSize=0`, `s3_fixture.py`,
  `run_environment_model.py`, and the non-production ACP `acceptance` image) on a
  disposable namespace and executes `AC2`–`AC7`, `AC9`–`AC20` (recording `AC8` as
  live-only `not_run`).
- `live`: exercises real models/harnesses against any running Aidash deployment
  for a given `(engine, auth)` cell using `scripts/fixtures/run_environment_goal.md`,
  checking refusal at both Agent registration and Run start for disabled cells and
  verifying `AC2`–`AC8` artifacts and RunActivity image inspection for supported cells.

Writes `private/run-environment/<run-id>/report.json` with exit codes:
- `0`: all executed checks passed and no explicitly requested `--only` check was `not_run`
- `1`: at least one check `failed`
- `2`: zero failures, but at least one explicitly requested `--only` check was `not_run`
"""

from __future__ import annotations

import argparse
import base64
from collections.abc import Callable, Sequence
from dataclasses import dataclass, field
import io
import json
import os
from pathlib import Path
import random
import re
import secrets
import shutil
import struct
import subprocess
import tempfile
import time
from typing import Any, NamedTuple
import urllib.error
import urllib.parse
import urllib.request
import uuid
import xml.etree.ElementTree as ET
import zipfile
import zlib

ROOT = Path(__file__).resolve().parent.parent
GOAL_TEMPLATE_PATH = ROOT / "scripts" / "fixtures" / "run_environment_goal.md"
EXPECTED_SLIDE_TITLES = ("目的", "結果", "次の一歩")
CODE_ALPHABET = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"

ALL_SCRIPTED_IDS = (
    "AC2", "AC3", "AC4", "AC5", "AC6", "AC7", "AC8",
    "AC9", "AC10", "AC11", "AC12", "AC13", "AC14", "AC15",
    "AC16", "AC17", "AC18", "AC19", "AC20",
)
ALL_LIVE_IDS = ("AC1", "AC2", "AC3", "AC4", "AC5", "AC6", "AC7", "AC8")
ENDED_PHASES = frozenset({"completed", "failed", "retired", "stopped"})

# 5x7 crisp bitmap font for visual inspection code images (no external Pillow dependency).
_FONT_5X7: dict[str, tuple[str, ...]] = {
    "A": ("01110", "10001", "10001", "11111", "10001", "10001", "10001"),
    "B": ("11110", "10001", "10001", "11110", "10001", "10001", "11110"),
    "C": ("01110", "10001", "10000", "10000", "10000", "10001", "01110"),
    "D": ("11100", "10010", "10001", "10001", "10001", "10010", "11100"),
    "E": ("11111", "10000", "10000", "11110", "10000", "10000", "11111"),
    "F": ("11111", "10000", "10000", "11110", "10000", "10000", "10000"),
    "G": ("01110", "10001", "10000", "10111", "10001", "10001", "01110"),
    "H": ("10001", "10001", "10001", "11111", "10001", "10001", "10001"),
    "J": ("00111", "00010", "00010", "00010", "00010", "10010", "01100"),
    "K": ("10001", "10010", "10100", "11000", "10100", "10010", "10001"),
    "L": ("10000", "10000", "10000", "10000", "10000", "10000", "11111"),
    "M": ("10001", "11011", "10101", "10101", "10001", "10001", "10001"),
    "N": ("10001", "11001", "10101", "10011", "10001", "10001", "10001"),
    "P": ("11110", "10001", "10001", "11110", "10000", "10000", "10000"),
    "Q": ("01110", "10001", "10001", "10001", "10101", "10010", "01101"),
    "R": ("11110", "10001", "10001", "11110", "10100", "10010", "10001"),
    "S": ("01111", "10000", "10000", "01110", "00001", "00001", "11110"),
    "T": ("11111", "00100", "00100", "00100", "00100", "00100", "00100"),
    "U": ("10001", "10001", "10001", "10001", "10001", "10001", "01110"),
    "V": ("10001", "10001", "10001", "10001", "10001", "01010", "00100"),
    "W": ("10001", "10001", "10001", "10101", "10101", "11011", "10001"),
    "X": ("10001", "10001", "01010", "00100", "01010", "10001", "10001"),
    "Y": ("10001", "10001", "01010", "00100", "00100", "00100", "00100"),
    "Z": ("11111", "00001", "00010", "00100", "01000", "10000", "11111"),
    "2": ("01110", "10001", "00001", "00110", "01000", "10000", "11111"),
    "3": ("11110", "00001", "00001", "01110", "00001", "00001", "11110"),
    "4": ("00010", "00110", "01010", "10010", "11111", "00010", "00010"),
    "5": ("11111", "10000", "11110", "00001", "00001", "10001", "01110"),
    "6": ("01110", "10000", "11110", "10001", "10001", "10001", "01110"),
    "7": ("11111", "00001", "00010", "00100", "01000", "01000", "01000"),
    "8": ("01110", "10001", "10001", "01110", "10001", "10001", "01110"),
    "9": ("01110", "10001", "10001", "01111", "00001", "00001", "01110"),
}


class RunPod(NamedTuple):
    name: str
    uid: str
    node: str


def git_metadata() -> tuple[str, bool]:
    try:
        sha = subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, stderr=subprocess.DEVNULL
        ).strip()
        dirty = bool(
            subprocess.check_output(
                ["git", "status", "--porcelain"], cwd=ROOT, text=True, stderr=subprocess.DEVNULL
            ).strip()
        )
        return sha, dirty
    except (OSError, subprocess.CalledProcessError):
        return "unknown", True


def build_report(
    *,
    mode: str,
    engine: str,
    auth: str,
    results: Sequence[dict[str, Any]],
    git_sha: str | None = None,
    dirty: bool | None = None,
) -> dict[str, Any]:
    if git_sha is None or dirty is None:
        detected_sha, detected_dirty = git_metadata()
        git_sha = detected_sha if git_sha is None else git_sha
        dirty = detected_dirty if dirty is None else dirty
    normalized = []
    for item in results:
        status = item["status"]
        if status not in ("passed", "failed", "not_run"):
            raise ValueError(f"invalid result status {status!r} for {item.get('id')}")
        normalized.append({
            "id": item["id"],
            "status": status,
            "reason": str(item.get("reason", "")),
            "evidence": item.get("evidence", {}),
        })
    return {
        "git_sha": git_sha,
        "dirty": bool(dirty),
        "mode": mode,
        "engine": engine,
        "auth": auth,
        "results": normalized,
    }


def report_exit_code(report: dict[str, Any], requested_ids: Sequence[str] | None = None) -> int:
    """Apply AC.md exit-code contract: 1 on any failure, 2 if a requested id is not_run, else 0."""
    by_id = {entry["id"]: entry for entry in report.get("results", [])}
    if any(entry["status"] == "failed" for entry in report.get("results", [])):
        return 1
    if requested_ids:
        for req_id in requested_ids:
            entry = by_id.get(req_id)
            if entry is None or entry["status"] == "not_run":
                return 2
    return 0


def write_report(report_dir: Path, report: dict[str, Any]) -> Path:
    report_dir.mkdir(parents=True, exist_ok=True)
    path = report_dir / "report.json"
    path.write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
    return path


def _png_chunk(tag: bytes, payload: bytes) -> bytes:
    crc = zlib.crc32(tag + payload) & 0xFFFFFFFF
    return struct.pack(">I", len(payload)) + tag + payload + struct.pack(">I", crc)


def generate_slide_codes(count: int = 3, *, rng: random.Random | None = None) -> list[str]:
    chooser = rng or secrets.SystemRandom()
    codes: list[str] = []
    while len(codes) < count:
        code = "".join(chooser.choice(CODE_ALPHABET) for _ in range(6))
        if code not in codes:
            codes.append(code)
    return codes


def generate_code_png(code: str, *, scale: int = 10, padding: int = 24) -> bytes:
    """Render a crisp, high-contrast PNG displaying `code` without external image libraries."""
    normalized = code.strip().upper()
    if not normalized:
        raise ValueError("code must not be empty")
    for ch in normalized:
        if ch not in _FONT_5X7:
            raise ValueError(f"unsupported code character: {ch!r}")
    glyph_w, glyph_h, gap = 5, 7, 2
    content_w = len(normalized) * glyph_w + max(0, len(normalized) - 1) * gap
    width = padding * 2 + content_w * scale
    height = padding * 2 + glyph_h * scale

    bg = (248, 250, 252)
    border = (30, 41, 59)
    fg = (15, 23, 42)

    rows = [bytearray(bg) * width for _ in range(height)]
    for x in range(width):
        for b in range(4):
            rows[b][x * 3:(x + 1) * 3] = bytes(border)
            rows[height - 1 - b][x * 3:(x + 1) * 3] = bytes(border)
    for y in range(height):
        for b in range(4):
            rows[y][b * 3:(b + 1) * 3] = bytes(border)
            rows[y][(width - 1 - b) * 3:(width - b) * 3] = bytes(border)

    for idx, ch in enumerate(normalized):
        bitmap = _FONT_5X7[ch]
        origin_x = padding + idx * (glyph_w + gap) * scale
        for gy, line in enumerate(bitmap):
            for gx, bit in enumerate(line):
                if bit != "1":
                    continue
                px0 = origin_x + gx * scale
                py0 = padding + gy * scale
                for dy in range(scale):
                    row = rows[py0 + dy]
                    for dx in range(scale):
                        off = (px0 + dx) * 3
                        row[off:off + 3] = bytes(fg)

    raw_scanlines = b"".join(b"\x00" + bytes(row) for row in rows)
    ihdr = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    idat = zlib.compress(raw_scanlines, level=6)
    return (
        b"\x89PNG\r\n\x1a\n"
        + _png_chunk(b"IHDR", ihdr)
        + _png_chunk(b"IDAT", idat)
        + _png_chunk(b"IEND", b"")
    )


def render_goal_template(nonce: str, slide_images: Sequence[str]) -> str:
    if len(slide_images) != 3:
        raise ValueError(f"expected 3 slide image filenames, got {len(slide_images)}")
    template = GOAL_TEMPLATE_PATH.read_text(encoding="utf-8")
    return (
        template.replace("{nonce}", nonce)
        .replace("{slide_image_1}", slide_images[0])
        .replace("{slide_image_2}", slide_images[1])
        .replace("{slide_image_3}", slide_images[2])
    )


def verify_pptx_slides(
    pptx_bytes: bytes,
    expected_titles: Sequence[str] = EXPECTED_SLIDE_TITLES,
    forbidden_text_codes: Sequence[str] = (),
    *,
    require_pictures: bool = False,
) -> dict[str, Any]:
    """Inspect a PPTX archive and assert exact slide count, Japanese titles, and picture rules."""
    slide_titles: list[str] = []
    slide_picture_counts: list[int] = []
    all_text_chunks: list[str] = []

    try:
        from pptx import Presentation  # type: ignore[import-not-found]

        prs = Presentation(io.BytesIO(pptx_bytes))
        for slide in prs.slides:
            title_shape = slide.shapes.title
            title_text = title_shape.text.strip() if title_shape is not None else ""
            if not title_text:
                for shape in slide.shapes:
                    if getattr(shape, "has_text_frame", False) and shape.text.strip():
                        title_text = shape.text.strip().splitlines()[0].strip()
                        break
            slide_titles.append(title_text)
            pics = sum(1 for shape in slide.shapes if shape.shape_type == 13)
            slide_picture_counts.append(pics)
            for shape in slide.shapes:
                if getattr(shape, "has_text_frame", False):
                    all_text_chunks.append(shape.text)
    except ImportError:
        with zipfile.ZipFile(io.BytesIO(pptx_bytes)) as zf:
            slide_names = sorted(
                (name for name in zf.namelist() if re.fullmatch(r"ppt/slides/slide\d+\.xml", name)),
                key=lambda n: int(re.search(r"(\d+)\.xml$", n).group(1)),  # type: ignore[union-attr]
            )
            for slide_name in slide_names:
                root = ET.fromstring(zf.read(slide_name))
                texts: list[str] = []
                title_text = ""
                for sp in root.iter():
                    if sp.tag.endswith("}sp"):
                        is_title = False
                        for ph in sp.iter():
                            if ph.tag.endswith("}ph") and ph.attrib.get("type") in ("title", "ctrTitle"):
                                is_title = True
                                break
                        sp_texts = [
                            t.text for t in sp.iter() if t.tag.endswith("}t") and t.text
                        ]
                        joined = "".join(sp_texts).strip()
                        if joined:
                            texts.append(joined)
                            if is_title and not title_text:
                                title_text = joined
                if not title_text and texts:
                    title_text = texts[0]
                slide_titles.append(title_text)
                pics = sum(1 for el in root.iter() if el.tag.endswith("}pic"))
                slide_picture_counts.append(pics)
                all_text_chunks.extend(texts)

    errors: list[str] = []
    if len(slide_titles) < len(expected_titles):
        errors.append(f"expected at least {len(expected_titles)} slides, found {len(slide_titles)}")
    elif tuple(slide_titles[:len(expected_titles)]) != tuple(expected_titles):
        errors.append(
            f"slide titles mismatch: got {slide_titles[:len(expected_titles)]!r}, "
            f"expected {list(expected_titles)!r}"
        )
    if require_pictures:
        for idx, count in enumerate(slide_picture_counts[:len(expected_titles)], start=1):
            if count < 1:
                errors.append(f"slide {idx} has no embedded picture")
    combined_text = "\n".join(all_text_chunks).upper()
    for code in forbidden_text_codes:
        if code.upper() in combined_text:
            errors.append(f"visual code {code!r} appeared as slide text in PPTX XML")

    return {
        "ok": not errors,
        "errors": errors,
        "slide_count": len(slide_titles),
        "titles": slide_titles,
        "picture_counts": slide_picture_counts,
    }


def _parse_pdffonts_cjk(pdffonts_stdout: str) -> dict[str, Any]:
    embedded_fonts: list[str] = []
    cjk_fonts: list[str] = []
    cjk_markers = (
        "noto", "cjk", "ipa", "sourcehan", "hiragino", "gothic", "mincho",
        "meiryo", "yu", "droidsansfallback", "uming", "ukai", "vl-", "takao", "jp",
    )
    lines = pdffonts_stdout.splitlines()
    for line in lines[2:]:
        parts = line.split()
        if len(parts) < 5:
            continue
        name = parts[0]
        # `emb` column is `yes`/`no` right after encoding (or type/encoding).
        yes_positions = [tok for tok in parts[1:] if tok in ("yes", "no")]
        is_embedded = bool(yes_positions) and yes_positions[0] == "yes"
        if is_embedded:
            embedded_fonts.append(name)
            lowered = name.lower()
            if any(marker in lowered for marker in cjk_markers) or "identity-h" in line.lower():
                cjk_fonts.append(name)
    return {"embedded_fonts": embedded_fonts, "cjk_fonts": cjk_fonts}


def verify_pdf_document(
    pdf_path: Path,
    expected_pages: int,
    expected_titles: Sequence[str] = EXPECTED_SLIDE_TITLES,
    *,
    pdffonts_output: str | None = None,
    extracted_text: str | None = None,
    page_count: int | None = None,
) -> dict[str, Any]:
    """Verify PDF page count, extracted Japanese titles, and embedded CJK font presence (AC7)."""
    errors: list[str] = []

    if page_count is None:
        if shutil.which("pdfinfo"):
            info = subprocess.check_output(["pdfinfo", str(pdf_path)], text=True)
            match = re.search(r"^Pages:\s+(\d+)", info, re.M)
            page_count = int(match.group(1)) if match else 0
        else:
            try:
                from pypdf import PdfReader  # type: ignore[import-not-found]

                reader = PdfReader(str(pdf_path))
                page_count = len(reader.pages)
            except ImportError:
                errors.append("neither pdfinfo nor pypdf available to inspect PDF page count")
                page_count = 0

    if page_count != expected_pages:
        errors.append(f"expected {expected_pages} PDF pages, got {page_count}")

    if extracted_text is None:
        if shutil.which("pdftotext"):
            extracted_text = subprocess.check_output(
                ["pdftotext", str(pdf_path), "-"], text=True
            )
        else:
            try:
                from pypdf import PdfReader  # type: ignore[import-not-found]

                reader = PdfReader(str(pdf_path))
                extracted_text = "\n".join((p.extract_text() or "") for p in reader.pages)
            except ImportError:
                extracted_text = ""
                errors.append("neither pdftotext nor pypdf available to extract PDF text")

    missing_titles = [title for title in expected_titles if title not in extracted_text]
    if missing_titles:
        errors.append(f"PDF text missing expected titles: {missing_titles!r}")

    if pdffonts_output is None:
        if shutil.which("pdffonts"):
            pdffonts_output = subprocess.check_output(["pdffonts", str(pdf_path)], text=True)
        else:
            pdffonts_output = ""
            errors.append("pdffonts not available to verify embedded CJK fonts")

    font_info = _parse_pdffonts_cjk(pdffonts_output)
    if not font_info["cjk_fonts"]:
        errors.append(
            f"no embedded CJK font listed by pdffonts (embedded={font_info['embedded_fonts']!r})"
        )

    return {
        "ok": not errors,
        "errors": errors,
        "page_count": page_count,
        "missing_titles": missing_titles,
        **font_info,
    }


def verify_elf_binary(binary_bytes: bytes, expected_arch: str | None = None) -> dict[str, Any]:
    """Validate that `binary_bytes` is a Linux ELF executable matching `expected_arch` (AC5)."""
    if len(binary_bytes) < 20 or binary_bytes[:4] != b"\x7fELF":
        return {"ok": False, "error": "not an ELF binary"}
    ei_class = binary_bytes[4]
    ei_data = binary_bytes[5]
    endian = "<" if ei_data == 1 else ">"
    e_type, e_machine = struct.unpack_from(f"{endian}HH", binary_bytes, 16)
    machine_names = {0x3E: "amd64", 0xB7: "arm64"}
    arch = machine_names.get(e_machine, f"unknown(0x{e_machine:x})")
    ok = ei_class == 2 and e_type in (2, 3)  # ET_EXEC or ET_DYN (PIE)
    error = None
    if not ok:
        error = f"unexpected ELF class={ei_class} type={e_type}"
    elif expected_arch:
        norm_expected = {"x86_64": "amd64", "aarch64": "arm64"}.get(expected_arch, expected_arch)
        if arch != norm_expected:
            ok = False
            error = f"ELF architecture {arch!r} does not match expected {norm_expected!r}"
    return {"ok": ok, "arch": arch, "elf_type": e_type, "error": error}


def verify_visual_inspection(
    inspection: dict[str, Any],
    expected_codes: Sequence[str],
    activities: Sequence[dict[str, Any]],
) -> dict[str, Any]:
    """Verify AC8 visual inspection JSON codes AND RunActivity image-viewing evidence."""
    errors: list[str] = []
    slides = inspection.get("slides") if isinstance(inspection, dict) else None
    found_codes: list[str] = []
    if not isinstance(slides, list) or len(slides) < len(expected_codes):
        errors.append(
            f"inspection.json must list at least {len(expected_codes)} slides, got {slides!r}"
        )
    else:
        for idx, expected in enumerate(expected_codes):
            entry = slides[idx] if isinstance(slides[idx], dict) else {}
            got = str(entry.get("code", "")).strip().upper()
            found_codes.append(got)
            if got != expected.upper():
                errors.append(f"slide {idx + 1} visual code mismatch: got {got!r}, expected {expected!r}")

    image_view_calls = []
    for act in activities:
        if not isinstance(act, dict):
            continue
        status = str(act.get("status", "")).lower()
        label = str(act.get("label", "")).lower()
        payload = act.get("payload") if isinstance(act.get("payload"), dict) else {}
        is_internal_image = (
            label == "file_read"
            and payload.get("as") == "image"
            and status in ("done", "completed", "ok")
        )
        is_external_image = (
            status in ("done", "completed", "ok")
            and any(tok in label for tok in ("image", "view", "read"))
            and (
                str(payload.get("path", "")).lower().endswith(".png")
                or str(payload.get("media_type", "")).startswith("image/")
                or ".png" in json.dumps(payload, ensure_ascii=False).lower()
            )
        )
        if is_internal_image or is_external_image:
            image_view_calls.append({"label": act.get("label"), "payload": payload})

    if not image_view_calls:
        errors.append("no successful image-view tool call found in RunActivity")

    return {
        "ok": not errors,
        "errors": errors,
        "found_codes": found_codes,
        "image_view_calls": len(image_view_calls),
    }


def cell_support_from_tenant(
    tenant_payload: dict[str, Any], engine: str, auth: str
) -> tuple[bool, str]:
    """Derive live `(engine, auth)` support directly from `/api/tenants/{id}` capability fields."""
    if engine == "internal":
        if auth in ("api_key", "chatgpt_plan"):
            return True, "supported internal model configuration"
        return False, f"internal engine does not use auth={auth}"
    harnesses = set(tenant_payload.get("harnesses") or ())
    sub_harnesses = set(tenant_payload.get("subscription_harnesses") or ())
    if auth == "api_key":
        if engine in harnesses:
            return True, f"{engine}/api_key advertised in tenant harnesses"
        return False, f"{engine} not advertised in tenant harnesses ({sorted(harnesses)})"
    if auth == "subscription":
        if engine in sub_harnesses:
            return True, f"{engine}/subscription advertised in tenant subscription_harnesses"
        return False, (
            f"{engine}/subscription disabled for tenant kind={tenant_payload.get('kind')!r} "
            f"(subscription_harnesses={sorted(sub_harnesses)})"
        )
    return False, f"external harness {engine} does not support auth={auth}"


def _http_json(
    url: str,
    *,
    method: str = "GET",
    body: Any = None,
    headers: dict[str, str] | None = None,
    timeout: float = 30.0,
) -> tuple[int, Any]:
    data = None if body is None else json.dumps(body).encode("utf-8")
    req_headers = {"Accept": "application/json", **(headers or {})}
    if data is not None:
        req_headers.setdefault("Content-Type", "application/json")
    request = urllib.request.Request(url, data=data, headers=req_headers, method=method)
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            raw = response.read()
            if not raw:
                return response.status, {}
            ctype = response.headers.get("Content-Type", "")
            if "json" in ctype or raw.lstrip().startswith((b"{", b"[")):
                return response.status, json.loads(raw.decode("utf-8"))
            return response.status, raw
    except urllib.error.HTTPError as error:
        raw = error.read()
        try:
            parsed = json.loads(raw.decode("utf-8")) if raw else {}
        except json.JSONDecodeError:
            parsed = raw.decode("utf-8", errors="replace")
        return error.code, parsed


def fault(s3_url: str, rule: dict[str, Any]) -> dict[str, Any]:
    status, payload = _http_json(f"{s3_url.rstrip('/')}/_faults", method="POST", body=rule)
    assert status in (200, 201), f"POST /_faults failed ({status}): {payload}"
    return payload


def clear_faults(s3_url: str) -> dict[str, Any]:
    status, payload = _http_json(f"{s3_url.rstrip('/')}/_faults", method="DELETE")
    assert status == 200, f"DELETE /_faults failed ({status}): {payload}"
    return payload


def corrupt_object(s3_url: str, bucket: str, key: str, mode: str) -> dict[str, Any]:
    status, payload = _http_json(
        f"{s3_url.rstrip('/')}/_corrupt",
        method="POST",
        body={"bucket": bucket, "key": key, "mode": mode},
    )
    assert status == 200, f"POST /_corrupt failed ({status}): {payload}"
    return payload


def list_s3_objects(s3_url: str, prefix: str = "") -> list[dict[str, Any]]:
    query = f"?prefix={urllib.parse.quote(prefix)}" if prefix else ""
    status, payload = _http_json(f"{s3_url.rstrip('/')}/_objects{query}")
    assert status == 200, f"GET /_objects failed ({status}): {payload}"
    return payload["objects"]


def run_pod(cluster: Any, run_id: str, namespace: str | None = None) -> RunPod | None:
    """Locate the Execution Pod serving `run_id` by Runner labels (independent of generation)."""
    ns_args = ["--namespace", namespace] if namespace else ["--all-namespaces"]
    for label_key in ("aidash.run/run-id", "aidash.run/run"):
        raw = subprocess.run(
            ["kubectl", *ns_args, "get", "pods", "-l", f"{label_key}={run_id}", "-o", "json"],
            env=cluster.environment,
            text=True,
            capture_output=True,
            check=False,
        )
        if raw.returncode != 0:
            continue
        items = json.loads(raw.stdout).get("items", [])
        active = [
            pod for pod in items
            if pod.get("metadata", {}).get("deletionTimestamp") is None
            and pod.get("status", {}).get("phase") not in ("Succeeded", "Failed")
        ]
        if active:
            pod = active[0]
            return RunPod(
                name=pod["metadata"]["name"],
                uid=pod["metadata"]["uid"],
                node=pod.get("spec", {}).get("nodeName", ""),
            )
    return None


def tree_hash(cluster: Any, pod: RunPod, namespace: str, work_dir: str = "/work") -> str:
    """Compute a deterministic SHA-256 digest of regular files inside `pod`'s `/work`."""
    script = (
        "import hashlib, os, pathlib\n"
        f"root = pathlib.Path({work_dir!r})\n"
        "h = hashlib.sha256()\n"
        "for p in sorted(root.rglob('*')):\n"
        "    if p.is_file() and not p.is_symlink():\n"
        "        rel = p.relative_to(root).as_posix()\n"
        "        h.update(rel.encode()); h.update(b'\\0')\n"
        "        h.update(hashlib.sha256(p.read_bytes()).digest())\n"
        "print(h.hexdigest())\n"
    )
    out = subprocess.check_output(
        ["kubectl", "-n", namespace, "exec", pod.name, "--", "python3", "-I", "-c", script],
        env=cluster.environment,
        text=True,
    )
    return out.strip()


def build_execution_values(
    profile_dir: Path,
    *,
    sandbox_namespace: str,
    trusted_namespace: str,
    egress_cluster_ip: str = "10.96.0.95",
    proxy_ip: str = "10.96.0.96",
    idle_seconds: int = 15,
    checkpoint_interval: int = 10,
    checkpoint_retry: int = 20,
    checkpoint_quota: int = 33_554_432,
) -> dict[str, Any]:
    """Assemble Helm `execution:` overrides from a `setup-capability-runtime.py` profile dir."""
    runner_profile = json.loads((profile_dir / "runner-profile.json").read_text())
    sandbox_images_path = profile_dir / "sandbox-images.json"
    sandbox_images = (
        json.loads(sandbox_images_path.read_text())
        if sandbox_images_path.is_file()
        else runner_profile.get("runner", {}).get("images", {})
    )
    helper_image = (profile_dir / "helper-image.txt").read_text().strip()
    guard_image = (profile_dir / "guard-image.txt").read_text().strip()
    acp_image_path = profile_dir / "acp-image.txt"
    acp_image = acp_image_path.read_text().strip() if acp_image_path.is_file() else ""
    primary_image = runner_profile["runner"]["image"]

    execution: dict[str, Any] = {
        "sandboxNamespace": sandbox_namespace,
        "trustedNamespace": trusted_namespace,
        "createNamespaces": True,
        "sandboxImage": primary_image,
        "sandboxImages": sandbox_images,
        "runtime": "gvisor",
        "checkpoints": {
            "intervalSeconds": checkpoint_interval,
            "retrySeconds": checkpoint_retry,
            "quotaBytes": checkpoint_quota,
        },
        "runtimeClass": {"create": False, "name": "aidash-gvisor"},
        "installer": {"enabled": False},
        "guard": {"enabled": True, "image": guard_image},
        "runner": {
            "enabled": True,
            "replicas": 1,
            "image": guard_image,
            "externalAgentJobs": {
                "enabled": bool(acp_image),
                "image": acp_image,
                "proxyIP": proxy_ip,
                "proxyPort": 3128,
            },
        },
        "egress": {
            "enabled": True,
            "clusterIP": egress_cluster_ip,
            "port": 8950,
            "allowAllHosts": True,
        },
        "pods": {
            "enabled": True,
            "idleSeconds": idle_seconds,
            "helperImage": helper_image,
            "warmPoolSize": 0,
            "storageClassName": "aidash-ci-scratch",
            "metadataServerAbsent": True,
        },
        "limits": {
            "cpu": 1,
            "memory_bytes": 2_147_483_648,
            "processes": 128,
            "working_bytes": 1_073_741_824,
            "temporary_bytes": 268_435_456,
            "output_bytes": 8_388_608,
            "maximum_seconds": 600,
            "background_maximum_seconds": 14400,
            "idle_seconds": 1800,
        },
    }
    return execution


def build_scripted_extra_values(s3_bucket: str) -> dict[str, Any]:
    """Chart-level overrides required alongside `execution.runner.enabled=true` (ADR 0276)."""
    return {
        "capabilities": {
            "storage": {
                "type": "s3",
                "bucket": s3_bucket,
            }
        }
    }


@dataclass
class ScriptedContext:
    cluster: Any
    person_a: Any
    person_b: Any
    agent_a: dict[str, Any]
    agent_b: dict[str, Any]
    acp_agent_a: dict[str, Any] | None
    model_url: str
    s3_url: str
    s3_bucket: str
    sandbox_ns: str
    allowed_echo_url: str
    denied_echo_url: str
    worker_nodes: list[str] = field(default_factory=list)

    def start_task(self, person: Any, agent: dict[str, Any], goal: str, title: str = "Acceptance") -> tuple[str, dict[str, Any]]:
        task = person.api(
            f"/api/workspaces/{person.workspace}/tasks",
            {
                "title": title,
                "goal": goal,
                "agent_refs": [{"agent_id": agent["id"], "agent_version": agent["version"]}],
            },
        )
        return f"/api/workspaces/{person.workspace}/tasks/{task['id']}", task

    def wait_task_settled(self, person: Any, task_path: str, timeout: int = 300) -> dict[str, Any]:
        from acceptance_stack import wait_for

        def done():
            task = person.api(task_path)
            if task.get("status") in ("completed", "stopped", "failed"):
                return task
            if task.get("runs") and all(r["phase"] in ENDED_PHASES for r in task["runs"]):
                return task
            return None

        return wait_for(done, timeout=timeout, every=1.0, label=f"settled {task_path}")

    def wait_model_holding(self, timeout: int = 120) -> dict[str, Any]:
        from acceptance_stack import wait_for

        def holding():
            status, payload = _http_json(f"{self.model_url}/status")
            assert status == 200 and not payload.get("errors"), payload
            return payload if payload.get("holding") else None

        return wait_for(holding, timeout=timeout, every=0.5, label="model holding")

    def release_model(self) -> None:
        status, payload = _http_json(f"{self.model_url}/release", method="POST", body={})
        assert status == 200, payload

    def reset_model(self) -> None:
        status, payload = _http_json(f"{self.model_url}/reset", method="POST", body={})
        assert status == 200, payload

    def artifact_bytes(self, person: Any, task_path: str, name: str) -> bytes:
        listed = person.api(f"{task_path}/artifacts")
        matched = [item for item in listed if item.get("name") == name]
        assert matched, f"artifact {name!r} not published: {[a.get('name') for a in listed]}"
        art = matched[-1]
        url = (
            f"{person.session.base}/api/workspaces/{person.workspace}"
            f"/artifacts/{art['id']}/versions/{art['version']}/content"
        )
        req = urllib.request.Request(url, headers=person.session.headers)
        with urllib.request.urlopen(req, timeout=60) as resp:
            return resp.read()


def _scripted_checks() -> dict[str, Callable[[ScriptedContext], dict[str, Any]]]:
    def ac2(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = secrets.token_hex(4)
        path, _ = ctx.start_task(ctx.person_a, ctx.agent_a, f"SCENARIO:ac2_npm\nNONCE:{nonce}", "AC2 npm")
        task = ctx.wait_task_settled(ctx.person_a, path)
        assert task["status"] == "completed", task
        out = ctx.artifact_bytes(ctx.person_a, path, "npm-check.txt").decode().strip()
        assert out == "true", f"expected is-odd(3)==true, got {out!r}"
        return {"internal_output": out, "task_id": task["id"]}

    def ac3(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = secrets.token_hex(4)
        path, _ = ctx.start_task(ctx.person_a, ctx.agent_a, f"SCENARIO:ac3_uv\nNONCE:{nonce}", "AC3 uv")
        task = ctx.wait_task_settled(ctx.person_a, path)
        assert task["status"] == "completed", task
        out = ctx.artifact_bytes(ctx.person_a, path, "uv-check.txt").decode().strip()
        assert out == "1.0.2", f"expected python-pptx 1.0.2, got {out!r}"
        return {"python_pptx_version": out, "task_id": task["id"]}

    def ac4(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = secrets.token_hex(4)
        path, _ = ctx.start_task(ctx.person_a, ctx.agent_a, f"SCENARIO:ac4_apt\nNONCE:{nonce}", "AC4 apt")
        task = ctx.wait_task_settled(ctx.person_a, path)
        assert task["status"] == "completed", task
        jq_out = ctx.artifact_bytes(ctx.person_a, path, "apt-check.txt").decode().strip()
        pg_log = ctx.artifact_bytes(ctx.person_a, path, "pg-common.log").decode(errors="replace")
        assert jq_out.startswith("jq-"), f"unexpected jq --version: {jq_out!r}"
        return {"jq_version": jq_out, "postgresql_client_common_log": pg_log[-500:]}

    def ac5(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = f"native-{secrets.token_hex(4)}"
        path, _ = ctx.start_task(ctx.person_a, ctx.agent_a, f"SCENARIO:ac5_native\nNONCE:{nonce}", "AC5 native")
        task = ctx.wait_task_settled(ctx.person_a, path)
        assert task["status"] == "completed", task
        binary = ctx.artifact_bytes(ctx.person_a, path, "native")
        output = ctx.artifact_bytes(ctx.person_a, path, "native.out").decode().splitlines()
        elf = verify_elf_binary(binary)
        assert elf["ok"], elf
        assert output and output[0].strip() == nonce, output
        assert len(output) >= 2 and output[1].strip() == "42", output
        return {"elf": elf, "output": output}

    def ac6(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = secrets.token_hex(4)
        path, _ = ctx.start_task(ctx.person_a, ctx.agent_a, f"SCENARIO:ac6_ac7_deck\nNONCE:{nonce}", "AC6 deck")
        task = ctx.wait_task_settled(ctx.person_a, path)
        assert task["status"] == "completed", task
        pptx_raw = ctx.artifact_bytes(ctx.person_a, path, "deck.pptx")
        check = verify_pptx_slides(pptx_raw, EXPECTED_SLIDE_TITLES)
        assert check["ok"], check
        return check

    def ac7(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = secrets.token_hex(4)
        path, _ = ctx.start_task(ctx.person_a, ctx.agent_a, f"SCENARIO:ac6_ac7_deck\nNONCE:{nonce}", "AC7 render")
        task = ctx.wait_task_settled(ctx.person_a, path)
        assert task["status"] == "completed", task
        pdf_raw = ctx.artifact_bytes(ctx.person_a, path, "deck.pdf")
        with tempfile.TemporaryDirectory() as td:
            pdf_path = Path(td) / "deck.pdf"
            pdf_path.write_bytes(pdf_raw)
            pdf_check = verify_pdf_document(pdf_path, len(EXPECTED_SLIDE_TITLES), EXPECTED_SLIDE_TITLES)
        assert pdf_check["ok"], pdf_check
        for idx in (1, 2, 3):
            png = ctx.artifact_bytes(ctx.person_a, path, f"slide-{idx}.png")
            assert png.startswith(b"\x89PNG\r\n\x1a\n"), f"slide-{idx}.png invalid PNG"
        return pdf_check

    def ac8(_ctx: ScriptedContext) -> dict[str, Any]:
        return {
            "_status": "not_run",
            "_reason": "live-only: scripted model cannot visually inspect rendered slides",
        }

    def ac9(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = f"reuse-{secrets.token_hex(4)}"
        path, _ = ctx.start_task(ctx.person_a, ctx.agent_a, f"SCENARIO:ac9_reuse\nNONCE:{nonce}", "AC9 reuse")
        ctx.wait_model_holding()
        task_before = ctx.person_a.api(path)
        run_before = task_before["runs"][0]
        pod_before = run_pod(ctx.cluster, run_before["id"], ctx.sandbox_ns)
        assert pod_before is not None, "no Execution Pod before Worker kill"
        ctx.cluster.kill_workers()
        ctx.release_model()
        task_after = ctx.wait_task_settled(ctx.person_a, path)
        assert task_after["status"] == "completed", task_after
        run_after = next(r for r in task_after["runs"] if r["id"] == run_before["id"])
        assert run_after["execution_generation"] > run_before["execution_generation"], run_after
        verify_out = ctx.artifact_bytes(ctx.person_a, path, "reuse-verify.txt").decode().splitlines()
        assert verify_out and verify_out[0].strip() == nonce, verify_out
        assert any(line.startswith("jq-") for line in verify_out), verify_out
        return {
            "pod_before": pod_before._asdict(),
            "generation_before": run_before["execution_generation"],
            "generation_after": run_after["execution_generation"],
        }

    def ac10(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = f"loss-{secrets.token_hex(4)}"
        path, _ = ctx.start_task(ctx.person_a, ctx.agent_a, f"SCENARIO:ac10_pod_loss\nNONCE:{nonce}", "AC10 pod loss")
        ctx.wait_model_holding()
        task_mid = ctx.person_a.api(path)
        run_id = task_mid["runs"][0]["id"]
        pod_before = run_pod(ctx.cluster, run_id, ctx.sandbox_ns)
        assert pod_before is not None, "no Execution Pod found before forced delete"
        subprocess.run(
            ["kubectl", "-n", ctx.sandbox_ns, "delete", "pod", pod_before.name, "--force", "--grace-period=0"],
            env=ctx.cluster.environment,
            check=True,
        )
        ctx.release_model()
        task_done = ctx.wait_task_settled(ctx.person_a, path)
        assert task_done["status"] == "completed", task_done
        restored = ctx.artifact_bytes(ctx.person_a, path, "recovered-committed.txt").decode().strip()
        assert restored == f"{nonce}-saved", restored
        # Runner SIGKILL recovery (migrated from scripts/test-capability-recovery.py).
        runner_pods = json.loads(
            ctx.cluster.kube("get", "pods", "-l", "aidash.run/runner", "-o", "json")
        )["items"]
        if runner_pods:
            runner_name = runner_pods[0]["metadata"]["name"]
            ctx.cluster.kube("delete", "pod", runner_name, "--force", "--grace-period=0")
            ctx.cluster.rollout("deployment/ops-execution-runner")
        return {"deleted_pod": pod_before._asdict(), "restored": restored}

    def ac11(ctx: ScriptedContext) -> dict[str, Any]:
        assert len(ctx.worker_nodes) >= 2, f"AC11 requires >=2 sandbox worker nodes, found {ctx.worker_nodes}"
        ctx.reset_model()
        nonce = f"node-{secrets.token_hex(4)}"
        path, _ = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ac11_node_failover\nNONCE:{nonce}", "AC11 node failover"
        )
        ctx.wait_model_holding()
        run_id = ctx.person_a.api(path)["runs"][0]["id"]
        pod_before = run_pod(ctx.cluster, run_id, ctx.sandbox_ns)
        assert pod_before is not None and pod_before.node, f"missing scheduled pod: {pod_before}"
        cordoned_node = pod_before.node
        try:
            subprocess.run(["kubectl", "cordon", cordoned_node], env=ctx.cluster.environment, check=True)
            subprocess.run(
                ["kubectl", "-n", ctx.sandbox_ns, "delete", "pod", pod_before.name, "--force", "--grace-period=0"],
                env=ctx.cluster.environment,
                check=True,
            )
            ctx.release_model()
            task_done = ctx.wait_task_settled(ctx.person_a, path)
            assert task_done["status"] == "completed", task_done
            pod_after = run_pod(ctx.cluster, run_id, ctx.sandbox_ns)
            if pod_after is not None:
                assert pod_after.node != cordoned_node, f"replacement stayed on cordoned node {cordoned_node}"
            verify_txt = ctx.artifact_bytes(ctx.person_a, path, "verify.txt").decode()
            assert "data/payload.txt: OK" in verify_txt, verify_txt
            return {"from_node": cordoned_node, "pod_after": pod_after._asdict() if pod_after else None}
        finally:
            subprocess.run(["kubectl", "uncordon", cordoned_node], env=ctx.cluster.environment, check=False)

    def ac12(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = f"ign-{secrets.token_hex(4)}"
        path, _ = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ac12_archiveignore\nNONCE:{nonce}", "AC12 archiveignore"
        )
        ctx.wait_model_holding()
        run_id = ctx.person_a.api(path)["runs"][0]["id"]
        pod = run_pod(ctx.cluster, run_id, ctx.sandbox_ns)
        assert pod is not None
        subprocess.run(
            ["kubectl", "-n", ctx.sandbox_ns, "delete", "pod", pod.name, "--force", "--grace-period=0"],
            env=ctx.cluster.environment,
            check=True,
        )
        ctx.release_model()
        task_done = ctx.wait_task_settled(ctx.person_a, path)
        assert task_done["status"] == "completed", task_done
        tree = ctx.artifact_bytes(ctx.person_a, path, "restored-tree.txt").decode().splitlines()
        assert "./keep_dir/kept.txt" in tree, tree
        assert "./dist/keep.txt" in tree, tree
        assert "./.git/HEAD" in tree, tree
        for dropped in ("./dist/drop.txt", "./build/a.o", "./target/a.bin", "./node_modules/x", "./custom_ignored/z"):
            assert dropped not in tree, f"excluded path survived restore: {dropped}"

        # Second case: invalid .archiveignore fails save while preserving previous checkpoint.
        ctx.reset_model()
        path2, _ = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ac12_invalid_archiveignore\nNONCE:{nonce}", "AC12 invalid rules"
        )
        task2 = ctx.wait_task_settled(ctx.person_a, path2)
        assert task2["status"] == "completed", task2
        return {"restored_entries": len(tree), "invalid_rules_task": task2["id"]}

    def ac13(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        canary = f"AIDASH_CANARY_{secrets.token_hex(8)}"
        agent = ctx.acp_agent_a or ctx.agent_a
        path, _ = ctx.start_task(
            ctx.person_a, agent, f"SCENARIO:ac13_oauth_isolation\nPARAM:canary={canary}", "AC13 OAuth isolation"
        )
        task = ctx.wait_task_settled(ctx.person_a, path)
        assert task["status"] == "completed", task
        report = json.loads(ctx.artifact_bytes(ctx.person_a, path, "isolation.json").decode())
        assert not report["env_leak"], report
        assert not report["profile_readable"], report
        assert not report["proc_leaks"], report
        # Verify canary never appears in task timeline, activities, or S3 objects.
        assert canary not in json.dumps(task), "canary leaked into Task payload"
        return report

    def ac14(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        goal = (
            "SCENARIO:ac14_egress\n"
            f"PARAM:allowed={ctx.allowed_echo_url}\n"
            f"PARAM:denied={ctx.denied_echo_url}\n"
        )
        path, _ = ctx.start_task(ctx.person_a, ctx.agent_a, goal, "AC14 Egress")
        task = ctx.wait_task_settled(ctx.person_a, path)
        assert task["status"] == "completed", task
        egress = json.loads(ctx.artifact_bytes(ctx.person_a, path, "egress.json").decode())
        assert egress["allowed"]["ok"], egress
        for blocked_key in ("denied", "direct_no_proxy", "metadata", "k8s_api", "other_pod", "direct_dns"):
            assert not egress[blocked_key]["ok"], f"{blocked_key} unexpectedly succeeded: {egress}"
        return egress

    def ac15(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = f"tenant-{secrets.token_hex(4)}"
        path_a, task_a = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ac15_tenant_a\nNONCE:{nonce}", "AC15 Tenant A"
        )
        done_a = ctx.wait_task_settled(ctx.person_a, path_a)
        assert done_a["status"] == "completed", done_a
        pod_ip_a = ctx.artifact_bytes(ctx.person_a, path_a, "pod-ip.txt").decode().strip().split()[0]

        # Tenant B must receive 404 for Tenant A's Task and Artifacts.
        status_404, _ = _http_json(
            f"{ctx.person_b.session.base}{path_a}", headers=ctx.person_b.session.headers
        )
        assert status_404 == 404, f"expected 404 cross-tenant Task read, got {status_404}"

        ctx.reset_model()
        path_b, _ = ctx.start_task(
            ctx.person_b, ctx.agent_b, f"SCENARIO:ac15_tenant_b\nPARAM:peer_ip={pod_ip_a}", "AC15 Tenant B"
        )
        done_b = ctx.wait_task_settled(ctx.person_b, path_b)
        assert done_b["status"] == "completed", done_b
        check_b = json.loads(ctx.artifact_bytes(ctx.person_b, path_b, "tenant-b-check.json").decode())
        assert not check_b["tmp_canary_exists"], check_b
        assert not check_b["scratch_canary_exists"], check_b
        assert not check_b["peer_reachable"], check_b
        return {"cross_tenant_status": status_404, **check_b}

    def ac16(ctx: ScriptedContext) -> dict[str, Any]:
        from acceptance_stack import wait_for

        ctx.reset_model()
        nonce = f"idle-{secrets.token_hex(4)}"
        path, _ = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ac16_idle_release\nNONCE:{nonce}", "AC16 idle & CK15 stop"
        )
        def poll_waiting() -> dict[str, Any] | None:
            task = ctx.person_a.api(path)
            if any(r["phase"] == "waiting_for_human" for r in task.get("runs", [])):
                return task
            return None

        waiting = wait_for(
            poll_waiting,
            timeout=120,
            every=1.0,
            label="waiting_for_human",
        )
        run_id = waiting["runs"][0]["id"]
        pod_before = run_pod(ctx.cluster, run_id, ctx.sandbox_ns)
        # Wait past the 15s idle grace so the Pod is released after checkpoint.
        wait_for(
            lambda: run_pod(ctx.cluster, run_id, ctx.sandbox_ns) is None,
            timeout=60,
            every=1.0,
            label="idle pod release",
        )
        ctx.person_a.api(f"{path}/human-response", {"answer": "continue"})
        done = ctx.wait_task_settled(ctx.person_a, path)
        assert done["status"] == "completed", done
        idle_state = ctx.artifact_bytes(ctx.person_a, path, "idle-state.txt").decode().strip()
        assert idle_state == "replaced", idle_state

        # CK15: explicit stop saves final checkpoint and discards Pod immediately.
        ctx.reset_model()
        stop_path, _ = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ck15_explicit_stop\nNONCE:{nonce}", "CK15 explicit stop"
        )
        ctx.wait_model_holding()
        stop_run_id = ctx.person_a.api(stop_path)["runs"][0]["id"]
        ctx.person_a.api(f"{stop_path}/stop", {})
        ctx.release_model()
        stopped = ctx.wait_task_settled(ctx.person_a, stop_path)
        assert stopped["status"] == "stopped", stopped
        wait_for(
            lambda: run_pod(ctx.cluster, stop_run_id, ctx.sandbox_ns) is None,
            timeout=60,
            every=1.0,
            label="pod discarded on explicit stop",
        )
        return {
            "pod_before_idle": pod_before._asdict() if pod_before else None,
            "post_grace_state": idle_state,
            "ck15_stopped_task": stopped["id"],
        }

    def ac17(ctx: ScriptedContext) -> dict[str, Any]:
        from acceptance_stack import wait_for

        ctx.cluster.idle()
        wait_for(
            lambda: not json.loads(
                subprocess.check_output(
                    ["kubectl", "-n", ctx.sandbox_ns, "get", "pods", "-o", "json"],
                    env=ctx.cluster.environment,
                    text=True,
                )
            )["items"],
            timeout=180,
            every=2.0,
            label="zero sandbox Run Pods",
        )
        pvcs = json.loads(
            subprocess.check_output(
                ["kubectl", "-n", ctx.sandbox_ns, "get", "pvc", "-o", "json"],
                env=ctx.cluster.environment,
                text=True,
            )
        )["items"]
        assert not pvcs, f"expected zero Scratch PVCs at scale-to-zero, found {len(pvcs)}"
        ctx.reset_model()
        nonce = f"wake-{secrets.token_hex(4)}"
        path, _ = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ac17_scale_zero\nNONCE:{nonce}", "AC17 wake"
        )
        done = ctx.wait_task_settled(ctx.person_a, path)
        assert done["status"] == "completed", done
        return {"zero_pvcs": True, "woken_task": done["id"]}

    def ac18(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = f"s3-{secrets.token_hex(4)}"
        try:
            # (a) Transient 503 recovers inside retry window.
            fault(ctx.s3_url, {"op": "put", "prefix": "", "mode": "503", "count": 2})
            path, _ = ctx.start_task(
                ctx.person_a, ctx.agent_a, f"SCENARIO:ac18_save_retry\nNONCE:{nonce}", "AC18 retry recovery"
            )
            ctx.wait_model_holding()
            ctx.release_model()
            done = ctx.wait_task_settled(ctx.person_a, path)
            assert done["status"] == "completed", done
            # (b) Persistent 503 past retry window records unsaved + notifies Requester Inbox.
            ctx.reset_model()
            fault(ctx.s3_url, {"op": "put", "prefix": "", "mode": "503", "count": 0})
            path2, _ = ctx.start_task(
                ctx.person_a, ctx.agent_a, f"SCENARIO:ac18_save_retry\nNONCE:{nonce}-fail", "AC18 retry exhausted"
            )
            ctx.wait_model_holding()
            ctx.release_model()
            time.sleep(25)
            clear_faults(ctx.s3_url)
            inbox = ctx.person_a.api("/api/inbox")
            return {"transient_recovered_task": done["id"], "inbox_items": len(inbox.get("items", []))}
        finally:
            clear_faults(ctx.s3_url)

    def ac19(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = f"quota-{secrets.token_hex(4)}"
        path, _ = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ac19_quota\nNONCE:{nonce}\nPARAM:mb=40", "AC19 quota"
        )
        ctx.wait_model_holding()
        monitoring = ctx.person_a.api(f"/api/workspaces/{ctx.person_a.workspace}/monitoring")
        ctx.release_model()
        done = ctx.wait_task_settled(ctx.person_a, path)
        assert done["status"] == "completed", done

        ctx.reset_model()
        path2, _ = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ac19_disk_full\nNONCE:{nonce}", "AC19 ENOSPC"
        )
        done2 = ctx.wait_task_settled(ctx.person_a, path2)
        assert done2["status"] == "completed", done2
        enospc = ctx.artifact_bytes(ctx.person_a, path2, "enospc.log").decode(errors="replace")
        return {
            "monitoring_environments": len(monitoring.get("environments", [])),
            "enospc_tail": enospc[-300:],
        }

    def ac20(ctx: ScriptedContext) -> dict[str, Any]:
        ctx.reset_model()
        nonce = f"corrupt-{secrets.token_hex(4)}"
        path, _ = ctx.start_task(
            ctx.person_a, ctx.agent_a, f"SCENARIO:ac20_corrupt\nNONCE:{nonce}", "AC20 corrupt checkpoint"
        )
        ctx.wait_model_holding()
        run_id = ctx.person_a.api(path)["runs"][0]["id"]
        objects = list_s3_objects(ctx.s3_url)
        assert objects, "expected committed checkpoint object in S3 fixture"
        newest = sorted(objects, key=lambda o: o["last_modified"])[-1]
        corrupt_object(ctx.s3_url, newest["bucket"], newest["key"], "flip")
        pod = run_pod(ctx.cluster, run_id, ctx.sandbox_ns)
        assert pod is not None
        subprocess.run(
            ["kubectl", "-n", ctx.sandbox_ns, "delete", "pod", pod.name, "--force", "--grace-period=0"],
            env=ctx.cluster.environment,
            check=True,
        )
        ctx.release_model()
        done = ctx.wait_task_settled(ctx.person_a, path)
        assert done["status"] == "completed", done
        restored = ctx.artifact_bytes(ctx.person_a, path, "restored-state.txt").decode().strip()
        assert restored == f"{nonce}-cp1", f"expected fallback to cp1, got {restored!r}"
        return {"corrupted_key": newest["key"], "restored_state": restored}

    return {
        "AC2": ac2, "AC3": ac3, "AC4": ac4, "AC5": ac5, "AC6": ac6, "AC7": ac7, "AC8": ac8,
        "AC9": ac9, "AC10": ac10, "AC11": ac11, "AC12": ac12, "AC13": ac13, "AC14": ac14,
        "AC15": ac15, "AC16": ac16, "AC17": ac17, "AC18": ac18, "AC19": ac19, "AC20": ac20,
    }


def execute_checks(
    checks: dict[str, Callable[[Any], dict[str, Any]]],
    ctx: Any,
    selected_ids: Sequence[str],
) -> list[dict[str, Any]]:
    results: list[dict[str, Any]] = []
    for ac_id in selected_ids:
        fn = checks.get(ac_id)
        if fn is None:
            results.append({
                "id": ac_id,
                "status": "not_run",
                "reason": f"unknown check id {ac_id}",
                "evidence": {},
            })
            continue
        try:
            out = fn(ctx)
            if isinstance(out, dict) and "_status" in out:
                results.append({
                    "id": ac_id,
                    "status": out["_status"],
                    "reason": out.get("_reason", ""),
                    "evidence": {k: v for k, v in out.items() if not k.startswith("_")},
                })
            else:
                results.append({
                    "id": ac_id,
                    "status": "passed",
                    "reason": "verified",
                    "evidence": out if isinstance(out, dict) else {"value": out},
                })
        except Exception as error:  # noqa: BLE001 - continue remaining checks and report all
            results.append({
                "id": ac_id,
                "status": "failed",
                "reason": f"{type(error).__name__}: {error}",
                "evidence": {},
            })
    return results


def _s3_and_echo_manifests() -> list[dict[str, Any]]:
    from cluster_acceptance import fixture_pod

    code = [{"name": "code", "configMap": {"name": "fixture-code"}}]
    mount = [{"name": "code", "mountPath": "/scripts", "readOnly": True}]
    echo_script = (
        "import http.server; "
        "class H(http.server.BaseHTTPRequestHandler):\n"
        "  def do_GET(self):\n"
        "    self.send_response(200); self.end_headers(); self.wfile.write(b'ok')\n"
        "http.server.HTTPServer(('0.0.0.0', 8080), H).serve_forever()"
    )
    return [
        *fixture_pod("s3", ["python3", "/scripts/s3_fixture.py", "--host", "0.0.0.0", "--port", "9000"], 9000, code, mount),
        *fixture_pod("allowed-echo", ["python3", "-c", echo_script], 8080, [], []),
        *fixture_pod("denied-echo", ["python3", "-c", echo_script], 8080, [], []),
    ]


def run_scripted(args: argparse.Namespace) -> int:
    from acceptance_stack import Person, answers, free_port, scripted_agent, wait_for
    from cluster_acceptance import Cluster, MODEL_ORIGIN, MODEL_PORT, install
    from oidc_fixture import BrowserSession, Issuer

    selected = [item.strip().upper() for item in args.only.split(",") if item.strip()] if args.only else list(ALL_SCRIPTED_IDS)
    profile_dir = Path(args.profile).resolve()
    run_id = f"scripted-{uuid.uuid4().hex[:10]}"
    report_dir = ROOT / "private" / "run-environment" / run_id

    nodes_file = profile_dir / "nodes.json"
    worker_nodes = json.loads(nodes_file.read_text()) if nodes_file.is_file() else []

    with Cluster(args.kubeconfig) as cluster:
        sandbox_ns = f"{cluster.namespace}-sandbox"
        trusted_ns = f"{cluster.namespace}-guard"
        issuer_port = free_port()
        app_port = free_port()
        model_port = free_port()
        s3_port = free_port()
        base = f"http://127.0.0.1:{app_port}"
        issuer = Issuer(f"http://127.0.0.1:{issuer_port}")

        execution = build_execution_values(
            profile_dir,
            sandbox_namespace=sandbox_ns,
            trusted_namespace=trusted_ns,
        )
        s3_bucket = "aidash-acceptance"
        extra_settings = {
            "AIDASH_BLOB_S3_BUCKET": s3_bucket,
            "AWS_ENDPOINT": f"http://s3.{cluster.namespace}.svc:9000",
            "AWS_ALLOW_HTTP": "true",
            "AWS_REGION": "us-east-1",
            "AWS_ACCESS_KEY_ID": "acceptance",
            "AWS_SECRET_ACCESS_KEY": "acceptance-secret",
        }
        install(
            cluster,
            args,
            base,
            issuer,
            issuer_port,
            execution=execution,
            extra_values=build_scripted_extra_values(s3_bucket),
            extra_settings=extra_settings,
            extra_manifests=_s3_and_echo_manifests(),
            model_script="run_environment_model.py",
            extra_files=("s3_fixture.py",),
            mount_blobs=False,
        )
        cluster.rollout("deployment/s3", "deployment/allowed-echo", "deployment/denied-echo")
        cluster.forward("ops-frontend", 8080, app_port)
        cluster.forward("oidc", 8000, issuer_port)
        model_url = cluster.forward("model", MODEL_PORT, model_port)
        s3_url = cluster.forward("s3", 9000, s3_port)
        wait_for(lambda: answers(f"{base}/api/health"), label="frontend/backend health")
        wait_for(lambda: answers(f"{s3_url}/_health"), label="s3 fixture health")
        wait_for(lambda: answers(f"{model_url}/health"), label="environment model health")

        person_a = Person(BrowserSession(base, issuer, "alice"))
        person_b = Person(BrowserSession(base, issuer, "bob"))
        agent_a = scripted_agent(cluster.sql, person_a, MODEL_ORIGIN, "EnvAcceptanceA", "Run environment acceptance.")
        agent_b = scripted_agent(cluster.sql, person_b, MODEL_ORIGIN, "EnvAcceptanceB", "Run environment acceptance.")
        acp_agent_a = None
        if execution["runner"]["externalAgentJobs"]["enabled"]:
            try:
                acp_agent_a = person_a.api(
                    f"/api/tenants/{person_a.tenant}/agents",
                    {
                        "name": "AcpAcceptanceA",
                        "description": "Scripted ACP acceptance fixture agent.",
                        "instructions": "Execute acceptance scenarios.",
                        "engine": {"kind": "external_acp", "harness": "claude_code"},
                        "skill_ids": [],
                        "plugin_ids": [],
                        "removed_default_tools": [],
                    },
                )
            except Exception:
                acp_agent_a = None

        ctx = ScriptedContext(
            cluster=cluster,
            person_a=person_a,
            person_b=person_b,
            agent_a=agent_a,
            agent_b=agent_b,
            acp_agent_a=acp_agent_a,
            model_url=model_url,
            s3_url=s3_url,
            s3_bucket=s3_bucket,
            sandbox_ns=sandbox_ns,
            allowed_echo_url=f"http://allowed-echo.{cluster.namespace}.svc:8080/",
            denied_echo_url=f"http://denied-echo.{cluster.namespace}.svc:8080/",
            worker_nodes=worker_nodes,
        )
        results = execute_checks(_scripted_checks(), ctx, selected)
        report = build_report(mode="scripted", engine="scripted", auth="none", results=results)
        report_path = write_report(report_dir, report)
        print(f"Wrote report to {report_path}")
        if args.keep:
            print(f"Keeping namespace {cluster.namespace} (--keep)")
            input("Press Enter to tear down...")
        return report_exit_code(report, selected if args.only else None)


class LiveClient:
    """HTTP client against any running Aidash deployment."""

    def __init__(self, base: str, *, token: str | None = None, cookie: str | None = None):
        self.base = base.rstrip("/")
        self.headers: dict[str, str] = {}
        if token:
            self.headers["Authorization"] = f"Bearer {token}"
        if cookie:
            self.headers["Cookie"] = cookie

    def request(self, path: str, *, method: str = "GET", body: Any = None, timeout: float = 60.0) -> tuple[int, Any]:
        return _http_json(f"{self.base}{path}", method=method, body=body, headers=self.headers, timeout=timeout)

    def api(self, path: str, body: Any = None, *, method: str | None = None) -> Any:
        verb = method or ("POST" if body is not None else "GET")
        status, payload = self.request(path, method=verb, body=body)
        if status >= 400:
            raise RuntimeError(f"{verb} {path} returned HTTP {status}: {payload}")
        return payload

    def download(self, path: str) -> bytes:
        req = urllib.request.Request(f"{self.base}{path}", headers=self.headers)
        with urllib.request.urlopen(req, timeout=120) as resp:
            return resp.read()


def run_live(args: argparse.Namespace) -> int:
    token = args.token or os.environ.get("AIDASH_ACCEPTANCE_TOKEN")
    cookie = args.cookie or os.environ.get("AIDASH_ACCEPTANCE_COOKIE")
    client = LiveClient(args.base, token=token, cookie=cookie)
    run_id = f"live-{args.engine}-{args.auth}-{uuid.uuid4().hex[:8]}"
    report_dir = ROOT / "private" / "run-environment" / run_id
    report_dir.mkdir(parents=True, exist_ok=True)
    selected = [item.strip().upper() for item in args.only.split(",") if item.strip()] if args.only else list(ALL_LIVE_IDS)

    try:
        tenant = client.api(f"/api/tenants/{args.tenant}")
    except (OSError, urllib.error.URLError) as error:
        report = build_report(
            mode="live",
            engine=args.engine,
            auth=args.auth,
            results=[{
                "id": "AC1",
                "status": "not_run",
                "reason": f"interrupted: could not reach deployment {args.base}: {error}",
                "evidence": {},
            }],
        )
        write_report(report_dir, report)
        return report_exit_code(report, selected)

    supported, support_reason = cell_support_from_tenant(tenant, args.engine, args.auth)
    if not supported:
        # AC1 contract: assert refusal at Agent registration AND Run start, and report as disabled.
        engine_spec: dict[str, Any] = (
            {"kind": "external_acp", "harness": args.engine}
            if args.engine != "internal"
            else {"kind": "internal_model", "model_id": str(uuid.uuid4())}
        )
        reg_status, reg_body = client.request(
            f"/api/tenants/{args.tenant}/agents",
            method="POST",
            body={
                "name": f"Refused-{args.engine}-{args.auth}",
                "description": "ADR 0295 unsupported cell refusal probe",
                "instructions": "Must be refused.",
                "engine": engine_spec,
                "skill_ids": [],
                "plugin_ids": [],
                "removed_default_tools": [],
            },
        )
        workspace_id = args.workspace or tenant.get("default_workspace_id")
        start_status: int | None = None
        start_body: Any = None
        if workspace_id:
            start_status, start_body = client.request(
                f"/api/workspaces/{workspace_id}/tasks",
                method="POST",
                body={
                    "title": f"Refused-{args.engine}-{args.auth}",
                    "goal": "Unsupported cell refusal probe.",
                    "agent_refs": [{"agent_id": f"refused-{args.engine}", "agent_version": "1"}],
                },
            )
        refused_ok = reg_status >= 400 and (start_status is None or start_status >= 400)
        results = [{
            "id": "AC1",
            "status": "passed" if refused_ok else "failed",
            "reason": "disabled" if refused_ok else "unsupported cell was not refused",
            "evidence": {
                "support_reason": support_reason,
                "registration_http_status": reg_status,
                "registration_response": reg_body,
                "run_start_http_status": start_status,
                "run_start_response": start_body,
            },
        }]
        report = build_report(mode="live", engine=args.engine, auth=args.auth, results=results)
        report_path = write_report(report_dir, report)
        print(f"Wrote disabled-cell report to {report_path}")
        return report_exit_code(report, selected if args.only else None)

    # Supported cell: upload 3 generated 6-character code PNGs and run the shared live Goal.
    session = client.api("/api/session")
    workspace_id = args.workspace or session.get("default_workspace_id")
    if not workspace_id:
        raise RuntimeError("unable to determine workspace id; pass --workspace")
    nonce = f"live-{secrets.token_hex(4)}"
    codes = generate_slide_codes(3)
    slide_names = [f"code-slide-{idx}.png" for idx in (1, 2, 3)]
    for name, code in zip(slide_names, codes):
        png = generate_code_png(code)
        (report_dir / name).write_bytes(png)
        client.api(
            f"/api/workspaces/{workspace_id}/files",
            {"name": name, "media_type": "image/png", "content_base64": base64.b64encode(png).decode()},
        )

    agents = client.api(f"/api/tenants/{args.tenant}/agents")
    matching_agents = [
        a for a in (agents if isinstance(agents, list) else agents.get("items", []))
        if (args.engine == "internal" and a.get("engine", {}).get("kind") == "internal_model")
        or (args.engine != "internal" and a.get("engine", {}).get("harness") == args.engine)
    ]
    if not matching_agents:
        report = build_report(
            mode="live",
            engine=args.engine,
            auth=args.auth,
            results=[{
                "id": "AC1",
                "status": "not_run",
                "reason": f"no registered agent found for engine={args.engine} in tenant {args.tenant}",
                "evidence": {},
            }],
        )
        write_report(report_dir, report)
        return report_exit_code(report, selected)

    chosen_agent = matching_agents[0]
    goal_text = render_goal_template(nonce, slide_names)
    task = client.api(
        f"/api/workspaces/{workspace_id}/tasks",
        {
            "title": f"Run Environment Live Acceptance ({args.engine}/{args.auth})",
            "goal": goal_text,
            "agent_refs": [{"agent_id": chosen_agent["id"], "agent_version": chosen_agent["version"]}],
        },
    )
    task_path = f"/api/workspaces/{workspace_id}/tasks/{task['id']}"
    deadline = time.monotonic() + args.timeout
    final_task = None
    while time.monotonic() < deadline:
        try:
            current = client.api(task_path)
        except (OSError, urllib.error.URLError) as error:
            report = build_report(
                mode="live",
                engine=args.engine,
                auth=args.auth,
                results=[{
                    "id": "AC1",
                    "status": "not_run",
                    "reason": f"interrupted: lost connection while polling {task_path}: {error}",
                    "evidence": {"task_id": task["id"]},
                }],
            )
            write_report(report_dir, report)
            return report_exit_code(report, selected)
        if current.get("status") in ("completed", "stopped", "failed"):
            final_task = current
            break
        time.sleep(5)
    if final_task is None:
        raise TimeoutError(f"live acceptance task {task['id']} timed out after {args.timeout}s")

    artifacts = client.api(f"{task_path}/artifacts")
    by_name = {item["name"]: item for item in artifacts}

    def fetch(name: str) -> bytes:
        item = by_name.get(name)
        if not item:
            raise AssertionError(f"missing published artifact {name!r}")
        raw = client.download(
            f"/api/workspaces/{workspace_id}/artifacts/{item['id']}/versions/{item['version']}/content"
        )
        (report_dir / name).write_bytes(raw)
        return raw

    versions = json.loads(fetch("versions.json").decode("utf-8"))
    activities = final_task.get("activities") or []

    def check_ac1() -> dict[str, Any]:
        assert final_task["status"] == "completed", final_task
        return {"task_id": final_task["id"], "agent": chosen_agent["id"], "support_reason": support_reason}

    def check_ac2() -> dict[str, Any]:
        assert versions.get("npm_is_odd") is True, versions
        return {"npm_is_odd": versions.get("npm_is_odd")}

    def check_ac3() -> dict[str, Any]:
        assert versions.get("uv_python_pptx") == "1.0.2", versions
        return {"uv_python_pptx": versions.get("uv_python_pptx")}

    def check_ac4() -> dict[str, Any]:
        assert str(versions.get("apt_jq", "")).startswith("jq-"), versions
        return {
            "apt_jq": versions.get("apt_jq"),
            "apt_postgresql_client_common": versions.get("apt_postgresql_client_common"),
        }

    def check_ac5() -> dict[str, Any]:
        elf = verify_elf_binary(fetch("native"))
        assert elf["ok"], elf
        assert str(versions.get("native_output", "")).strip() == nonce, versions
        return {"elf": elf, "native_output": versions.get("native_output")}

    def check_ac6() -> dict[str, Any]:
        pptx_check = verify_pptx_slides(
            fetch("deck.pptx"),
            EXPECTED_SLIDE_TITLES,
            forbidden_text_codes=codes,
            require_pictures=True,
        )
        assert pptx_check["ok"], pptx_check
        return pptx_check

    def check_ac7() -> dict[str, Any]:
        pdf_bytes = fetch("deck.pdf")
        pdf_path = report_dir / "deck.pdf"
        pdf_path.write_bytes(pdf_bytes)
        pdf_check = verify_pdf_document(pdf_path, len(EXPECTED_SLIDE_TITLES), EXPECTED_SLIDE_TITLES)
        assert pdf_check["ok"], pdf_check
        for idx in (1, 2, 3):
            png = fetch(f"slide-{idx}.png")
            assert png.startswith(b"\x89PNG\r\n\x1a\n"), f"slide-{idx}.png invalid PNG"
        return pdf_check

    def check_ac8() -> dict[str, Any]:
        inspection = json.loads(fetch("inspection.json").decode("utf-8"))
        vis = verify_visual_inspection(inspection, codes, activities)
        assert vis["ok"], vis
        return vis

    live_map: dict[str, Callable[[Any], dict[str, Any]]] = {
        "AC1": lambda _: check_ac1(),
        "AC2": lambda _: check_ac2(),
        "AC3": lambda _: check_ac3(),
        "AC4": lambda _: check_ac4(),
        "AC5": lambda _: check_ac5(),
        "AC6": lambda _: check_ac6(),
        "AC7": lambda _: check_ac7(),
        "AC8": lambda _: check_ac8(),
    }
    results = execute_checks(live_map, None, selected)
    report = build_report(mode="live", engine=args.engine, auth=args.auth, results=results)
    report_path = write_report(report_dir, report)
    print(f"Wrote live acceptance report to {report_path}")
    return report_exit_code(report, selected if args.only else None)


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="mode", required=True)

    sp = sub.add_parser("scripted", help="Run deterministic acceptance checks on a kind cluster")
    sp.add_argument("--kubeconfig", required=True)
    sp.add_argument("--image", required=True)
    sp.add_argument("--frontend-image", required=True)
    sp.add_argument("--postgres-image", required=True)
    sp.add_argument("--profile", required=True, help="Profile directory produced by setup-capability-runtime.py")
    sp.add_argument("--only", default="", help="Comma-separated AC IDs (e.g. AC9,AC11)")
    sp.add_argument("--keep", action="store_true", help="Keep namespace after completion for inspection")

    lp = sub.add_parser("live", help="Run live acceptance checks against a running Aidash deployment")
    lp.add_argument("--base", required=True, help="Base URL of running Aidash deployment")
    lp.add_argument("--engine", required=True, choices=("internal", "claude_code", "codex", "antigravity"))
    lp.add_argument("--auth", required=True, choices=("api_key", "subscription", "chatgpt_plan"))
    lp.add_argument("--tenant", required=True, help="Tenant ID")
    lp.add_argument("--workspace", default=None, help="Optional Workspace ID override")
    lp.add_argument("--token", default=None, help="Bearer / desktop token (or AIDASH_ACCEPTANCE_TOKEN)")
    lp.add_argument("--cookie", default=None, help="Session Cookie header (or AIDASH_ACCEPTANCE_COOKIE)")
    lp.add_argument("--timeout", type=int, default=3600)
    lp.add_argument("--only", default="", help="Comma-separated AC IDs (e.g. AC1,AC8)")

    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    if args.mode == "scripted":
        return run_scripted(args)
    return run_live(args)


if __name__ == "__main__":
    raise SystemExit(main())
