#!/usr/bin/env python3
"""Manifest, Duty template, static-shell, and Python bundled tool tests for built-in Reports app (#1868)."""

from __future__ import annotations

import base64
import copy
import json
import pathlib
import re
import subprocess
import sys
import unittest
from urllib.parse import urlparse

APP_DIR = pathlib.Path(__file__).resolve().parent
MANIFEST_PATH = APP_DIR / "app.json"
INDEX_HTML_PATH = APP_DIR / "static" / "index.html"
STYLES_CSS_PATH = APP_DIR / "static" / "styles.css"
REPORTS_JS_PATH = APP_DIR / "static" / "reports.js"
MEASURE_TOOL_PATH = APP_DIR / "tools" / "measure_throughput.py"

ALLOWED_CDN_HOSTS = frozenset(
    {"cdn.jsdelivr.net", "unpkg.com", "cdnjs.cloudflare.com"}
)
ALLOWED_EFFECTS = frozenset({"records:read", "records:write", "notify"})
AIDASH_DATA_KINDS = frozenset(
    {"tasks", "runs", "drive", "people", "duties", "decisions", "spend", "settings"}
)
APP_MANIFEST_FIELDS = frozenset(
    {
        "schema_version",
        "id",
        "version",
        "name",
        "description",
        "source",
        "entry",
        "static_dir",
        "declared_effects",
        "bundled_tools",
        "cdn_dependencies",
        "duty_templates",
        "settings_schema",
    }
)
APP_MANIFEST_REQUIRED = frozenset(
    {"schema_version", "id", "version", "name", "source", "entry", "settings_schema"}
)
BUNDLED_TOOL_FIELDS = frozenset(
    {"name", "description", "runtime", "entry", "declared_effects", "input_schema"}
)
BUNDLED_TOOL_REQUIRED = frozenset({"name", "runtime", "entry"})
DUTY_TEMPLATE_REF_FIELDS = frozenset({"id", "version", "path", "router_script"})
DUTY_TEMPLATE_REF_REQUIRED = frozenset({"id", "version", "path"})
CDN_DEP_FIELDS = frozenset({"name", "version", "url", "integrity", "crossorigin"})
CDN_DEP_REQUIRED = frozenset({"name", "version", "url", "integrity"})
SRI_EXPECTED_BYTES = {"sha256": 32, "sha384": 48, "sha512": 64}

SEMVER_RE = re.compile(
    r"^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)"
    r"(?:-((?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*)"
    r"(?:\.(?:0|[1-9]\d*|\d*[a-zA-Z-][0-9a-zA-Z-]*))*))?"
    r"(?:\+([0-9a-zA-Z-]+(?:\.[0-9a-zA-Z-]+)*))?$"
)
APP_ID_RE = re.compile(r"^[a-z0-9][a-z0-9._-]{0,127}$")
TOOL_NAME_RE = re.compile(r"^[a-z][a-z0-9_-]{0,63}$")
INLINE_HANDLER_RE = re.compile(r"\son[a-z]+\s*=", re.IGNORECASE)

MEASURE_OUTPUT_SCHEMA = {
    "type": "object",
    "additionalProperties": False,
    "required": [
        "indicator_id",
        "node",
        "value",
        "unit",
        "sample_count",
        "status",
        "measured_at",
        "period_start",
        "period_end",
        "script_tool_version",
        "record_payload",
        "uses_model",
    ],
    "properties": {
        "indicator_id": {"type": "string"},
        "node": {"type": "string"},
        "value": {"type": ["number", "null"]},
        "unit": {"type": "string"},
        "sample_count": {"type": "integer", "minimum": 0},
        "status": {"type": "string", "enum": ["ok", "failed"]},
        "measured_at": {"type": "string"},
        "period_start": {"type": ["string", "null"]},
        "period_end": {"type": ["string", "null"]},
        "script_tool_version": {"type": "string"},
        "record_payload": {"type": "object"},
        "uses_model": {"const": False},
    },
}

MEASURE_EXAMPLE_TESTS = [
    {
        "name": "counts_done_tasks_in_period",
        "input": {
            "indicator_id": "kgi-throughput",
            "node": "default",
            "aggregation": "count",
            "unit": "tasks",
            "period_start": "2026-12-01T00:00:00Z",
            "period_end": "2026-12-31T23:59:59Z",
            "measured_at": "2026-12-19T03:00:00Z",
            "tasks": [
                {
                    "id": "t-1",
                    "status": "done",
                    "completed_at": "2026-12-05T10:00:00Z",
                },
                {
                    "id": "t-2",
                    "status": "done",
                    "completed_at": "2026-12-12T10:00:00Z",
                },
                {
                    "id": "t-3",
                    "status": "running",
                    "completed_at": None,
                },
                {
                    "id": "t-4",
                    "status": "done",
                    "completed_at": "2026-11-28T10:00:00Z",
                },
            ],
        },
        "expected_output": {
            "indicator_id": "kgi-throughput",
            "node": "default",
            "value": 2,
            "unit": "tasks",
            "sample_count": 2,
            "status": "ok",
            "measured_at": "2026-12-19T03:00:00Z",
            "period_start": "2026-12-01T00:00:00Z",
            "period_end": "2026-12-31T23:59:59Z",
            "script_tool_version": "aidash.reports.measure-throughput@1.0.0",
            "record_payload": {
                "indicator_id": "kgi-throughput",
                "value": 2,
                "unit": "tasks",
                "status": "ok",
                "measured_at": "2026-12-19T03:00:00Z",
                "sample_count": 2,
                "source_kind": "script_tool",
                "script_tool_version": "aidash.reports.measure-throughput@1.0.0",
            },
            "uses_model": False,
        },
    },
    {
        "name": "sums_numeric_values",
        "input": {
            "indicator_id": "kgi-points",
            "node": "node-eng",
            "aggregation": "sum",
            "unit": "points",
            "period_start": "2026-12-01T00:00:00Z",
            "period_end": "2026-12-31T23:59:59Z",
            "measured_at": "2026-12-19T03:00:00Z",
            "tasks": [
                {
                    "id": "t-1",
                    "status": "done",
                    "value": 3,
                    "completed_at": "2026-12-02T00:00:00Z",
                },
                {
                    "id": "t-2",
                    "status": "done",
                    "value": 5.5,
                    "completed_at": "2026-12-03T00:00:00Z",
                },
            ],
        },
        "expected_output": {
            "indicator_id": "kgi-points",
            "node": "node-eng",
            "value": 8.5,
            "unit": "points",
            "sample_count": 2,
            "status": "ok",
            "measured_at": "2026-12-19T03:00:00Z",
            "period_start": "2026-12-01T00:00:00Z",
            "period_end": "2026-12-31T23:59:59Z",
            "script_tool_version": "aidash.reports.measure-throughput@1.0.0",
            "record_payload": {
                "indicator_id": "kgi-points",
                "value": 8.5,
                "unit": "points",
                "status": "ok",
                "measured_at": "2026-12-19T03:00:00Z",
                "sample_count": 2,
                "source_kind": "script_tool",
                "script_tool_version": "aidash.reports.measure-throughput@1.0.0",
            },
            "uses_model": False,
        },
    },
]


def is_safe_relative_path(path: str) -> bool:
    if (
        not isinstance(path, str)
        or not path
        or path.startswith("/")
        or path.endswith("/")
        or any(ch in path for ch in ("\\", "\0", ":"))
        or any(ord(ch) < 32 or ord(ch) == 127 for ch in path)
    ):
        return False
    return all(seg not in ("", ".", "..") for seg in path.split("/"))


def is_valid_declared_effect(effect: str) -> bool:
    if not isinstance(effect, str):
        return False
    if effect in ALLOWED_EFFECTS:
        return True
    if effect.startswith("aidash:"):
        return effect.split(":", 1)[1] in AIDASH_DATA_KINDS
    return False


def validate_app_manifest(manifest: dict, app_dir: pathlib.Path) -> list[str]:
    """Mirror Rust AppManifest/BundledToolManifest/DutyTemplateRef/CdnDependency (#[serde(deny_unknown_fields)])."""
    errors: list[str] = []
    if not isinstance(manifest, dict):
        return ["manifest must be a JSON object"]

    unknown_top = sorted(set(manifest.keys()) - APP_MANIFEST_FIELDS)
    if unknown_top:
        errors.append(f"unknown top-level manifest field(s): {unknown_top}")
    missing_top = sorted(APP_MANIFEST_REQUIRED - set(manifest.keys()))
    if missing_top:
        errors.append(f"missing required manifest field(s): {missing_top}")

    if manifest.get("schema_version") != 1 or isinstance(manifest.get("schema_version"), bool):
        errors.append("schema_version must be integer 1")
    app_id = manifest.get("id")
    if not isinstance(app_id, str) or not APP_ID_RE.match(app_id):
        errors.append(f"invalid app id: {app_id!r}")
    version = manifest.get("version")
    if not isinstance(version, str) or not SEMVER_RE.match(version):
        errors.append(f"invalid app version: {version!r}")
    name = manifest.get("name")
    if not isinstance(name, str) or not name.strip() or any(ord(c) < 32 for c in name):
        errors.append(f"invalid app name: {name!r}")
    if manifest.get("source") not in {"builtin", "marketplace"}:
        errors.append(f"invalid source: {manifest.get('source')!r}")
    entry = manifest.get("entry")
    if not isinstance(entry, str) or not is_safe_relative_path(entry) or not entry.endswith(".ts"):
        errors.append(f"invalid entry: {entry!r}")
    elif not (app_dir / entry).is_file():
        errors.append(f"entry file missing: {entry}")

    static_dir = manifest.get("static_dir", "static")
    if not isinstance(static_dir, str) or not is_safe_relative_path(static_dir):
        errors.append(f"invalid static_dir: {static_dir!r}")
    elif static_dir in {"_aidash", "__aidash"} or static_dir.startswith(("_aidash/", "__aidash/")):
        errors.append(f"reserved static_dir: {static_dir!r}")
    elif not (app_dir / static_dir).is_dir():
        errors.append(f"static_dir missing: {static_dir}")

    for eff in manifest.get("declared_effects", []):
        if not is_valid_declared_effect(eff):
            errors.append(f"invalid app declared_effect: {eff!r}")

    seen_tools: set[str] = set()
    for idx, tool in enumerate(manifest.get("bundled_tools", [])):
        prefix = f"bundled_tools[{idx}]"
        if not isinstance(tool, dict):
            errors.append(f"{prefix}: must be object")
            continue
        unknown = sorted(set(tool.keys()) - BUNDLED_TOOL_FIELDS)
        if unknown:
            errors.append(f"{prefix}: unknown field(s) {unknown}")
        missing = sorted(BUNDLED_TOOL_REQUIRED - set(tool.keys()))
        if missing:
            errors.append(f"{prefix}: missing required field(s) {missing}")
        tname = tool.get("name")
        if not isinstance(tname, str) or tname.lower() == "shell" or not TOOL_NAME_RE.match(tname):
            errors.append(f"{prefix}: invalid tool name {tname!r}")
        elif tname in seen_tools:
            errors.append(f"{prefix}: duplicate tool name {tname!r}")
        else:
            seen_tools.add(tname)
        runtime = tool.get("runtime")
        if runtime not in {"deno", "python"}:
            errors.append(f"{prefix}: invalid runtime {runtime!r}")
        else:
            expected_ext = ".ts" if runtime == "deno" else ".py"
            tentry = tool.get("entry")
            if (
                not isinstance(tentry, str)
                or not is_safe_relative_path(tentry)
                or not tentry.endswith(expected_ext)
            ):
                errors.append(f"{prefix}: entry {tentry!r} must be safe relative {expected_ext} path")
            elif not (app_dir / tentry).is_file():
                errors.append(f"{prefix}: entry file missing: {tentry}")
        for eff in tool.get("declared_effects", []):
            if not is_valid_declared_effect(eff):
                errors.append(f"{prefix}: invalid declared_effect {eff!r}")
        input_schema = tool.get("input_schema", {"type": "object"})
        if not isinstance(input_schema, dict) or input_schema.get("type") != "object":
            errors.append(f"{prefix}: input_schema must be an object with type 'object'")

    for idx, dep in enumerate(manifest.get("cdn_dependencies", [])):
        prefix = f"cdn_dependencies[{idx}]"
        if not isinstance(dep, dict):
            errors.append(f"{prefix}: must be object")
            continue
        unknown = sorted(set(dep.keys()) - CDN_DEP_FIELDS)
        if unknown:
            errors.append(f"{prefix}: unknown field(s) {unknown}")
        missing = sorted(CDN_DEP_REQUIRED - set(dep.keys()))
        if missing:
            errors.append(f"{prefix}: missing required field(s) {missing}")
        dver = dep.get("version")
        if not isinstance(dver, str) or not SEMVER_RE.match(dver):
            errors.append(f"{prefix}: invalid semver {dver!r}")
        durl = dep.get("url")
        if not isinstance(durl, str):
            errors.append(f"{prefix}: url must be string")
        else:
            parsed = urlparse(durl)
            if parsed.scheme != "https" or parsed.hostname not in ALLOWED_CDN_HOSTS:
                errors.append(f"{prefix}: url must be https on allowlisted host: {durl!r}")
            if isinstance(dver, str) and dver not in parsed.path:
                errors.append(f"{prefix}: url must pin exact version {dver!r}: {durl!r}")
            if parsed.query or parsed.fragment or parsed.username or parsed.password:
                errors.append(f"{prefix}: url must not contain query/fragment/credentials")
        integrity = dep.get("integrity")
        if not isinstance(integrity, str) or "-" not in integrity:
            errors.append(f"{prefix}: invalid integrity {integrity!r}")
        else:
            alg, digest = integrity.split("-", 1)
            expected_len = SRI_EXPECTED_BYTES.get(alg)
            if expected_len is None:
                errors.append(f"{prefix}: unsupported SRI algorithm {alg!r}")
            else:
                try:
                    raw = base64.b64decode(digest, validate=True)
                    if len(raw) != expected_len:
                        errors.append(f"{prefix}: SRI digest byte length {len(raw)} != {expected_len}")
                except Exception:
                    errors.append(f"{prefix}: SRI digest is not valid base64")
        crossorigin = dep.get("crossorigin")
        if crossorigin is not None and crossorigin not in {"anonymous", "use-credentials"}:
            errors.append(f"{prefix}: invalid crossorigin {crossorigin!r}")

    for idx, tmpl in enumerate(manifest.get("duty_templates", [])):
        prefix = f"duty_templates[{idx}]"
        if not isinstance(tmpl, dict):
            errors.append(f"{prefix}: must be object")
            continue
        unknown = sorted(set(tmpl.keys()) - DUTY_TEMPLATE_REF_FIELDS)
        if unknown:
            errors.append(f"{prefix}: unknown field(s) {unknown}")
        missing = sorted(DUTY_TEMPLATE_REF_REQUIRED - set(tmpl.keys()))
        if missing:
            errors.append(f"{prefix}: missing required field(s) {missing}")
        tid = tmpl.get("id")
        if not isinstance(tid, str) or not APP_ID_RE.match(tid):
            errors.append(f"{prefix}: invalid id {tid!r}")
        tver = tmpl.get("version")
        if not isinstance(tver, str) or not SEMVER_RE.match(tver):
            errors.append(f"{prefix}: invalid version {tver!r}")
        tpath = tmpl.get("path")
        if not isinstance(tpath, str) or not is_safe_relative_path(tpath):
            errors.append(f"{prefix}: invalid path {tpath!r}")
        elif not (app_dir / tpath).is_file():
            errors.append(f"{prefix}: path file missing: {tpath}")
        router_script = tmpl.get("router_script")
        if router_script is not None:
            if not isinstance(router_script, str) or not is_safe_relative_path(router_script):
                errors.append(f"{prefix}: invalid router_script {router_script!r}")
            elif not (app_dir / router_script).is_file():
                errors.append(f"{prefix}: router_script file missing: {router_script}")

    settings_schema = manifest.get("settings_schema")
    if not isinstance(settings_schema, dict) or settings_schema.get("type") != "object":
        errors.append("settings_schema must be an object with type 'object'")

    return errors


def validate_against_schema(value, schema: dict, path: str = "$") -> list[str]:
    errors: list[str] = []
    if "const" in schema and value != schema["const"]:
        return [f"{path}: expected const {schema['const']!r}, got {value!r}"]
    if "enum" in schema and value not in schema["enum"]:
        return [f"{path}: {value!r} not in enum {schema['enum']!r}"]

    expected_type = schema.get("type")
    if isinstance(expected_type, list):
        matched = any(
            not validate_against_schema(value, {**schema, "type": t}, path)
            for t in expected_type
        )
        if not matched:
            errors.append(f"{path}: value {value!r} did not match any type in {expected_type}")
        return errors

    if expected_type == "object":
        if not isinstance(value, dict):
            return [f"{path}: expected object, got {type(value).__name__}"]
        for req in schema.get("required", []):
            if req not in value:
                errors.append(f"{path}: missing required property {req!r}")
        props = schema.get("properties", {})
        if schema.get("additionalProperties") is False:
            for key in value:
                if key not in props:
                    errors.append(f"{path}: unexpected property {key!r}")
        for key, prop_schema in props.items():
            if key in value:
                errors.extend(validate_against_schema(value[key], prop_schema, f"{path}.{key}"))
    elif expected_type == "array":
        if not isinstance(value, list):
            return [f"{path}: expected array, got {type(value).__name__}"]
        if "items" in schema:
            for idx, item in enumerate(value):
                errors.extend(validate_against_schema(item, schema["items"], f"{path}[{idx}]"))
    elif expected_type == "string":
        if not isinstance(value, str):
            return [f"{path}: expected string, got {type(value).__name__}"]
        if "minLength" in schema and len(value) < schema["minLength"]:
            errors.append(f"{path}: len {len(value)} < minLength {schema['minLength']}")
    elif expected_type == "integer":
        if isinstance(value, bool) or not isinstance(value, int):
            return [f"{path}: expected integer, got {type(value).__name__}"]
        if "minimum" in schema and value < schema["minimum"]:
            errors.append(f"{path}: {value} < minimum {schema['minimum']}")
        if "maximum" in schema and value > schema["maximum"]:
            errors.append(f"{path}: {value} > maximum {schema['maximum']}")
    elif expected_type == "number":
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            return [f"{path}: expected number, got {type(value).__name__}"]
        if "minimum" in schema and value < schema["minimum"]:
            errors.append(f"{path}: {value} < minimum {schema['minimum']}")
        if "maximum" in schema and value > schema["maximum"]:
            errors.append(f"{path}: {value} > maximum {schema['maximum']}")
    elif expected_type == "boolean":
        if not isinstance(value, bool):
            return [f"{path}: expected boolean, got {type(value).__name__}"]
    elif expected_type == "null":
        if value is not None:
            return [f"{path}: expected null, got {type(value).__name__}"]
    return errors


class ReportsManifestTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
        cls.schema = cls.manifest["settings_schema"]

    def test_strict_app_manifest_schema(self) -> None:
        self.assertEqual(validate_app_manifest(self.manifest, APP_DIR), [])

        bad_top = copy.deepcopy(self.manifest)
        bad_top["extra_field"] = True
        self.assertTrue(any("extra_field" in e for e in validate_app_manifest(bad_top, APP_DIR)))

        bad_tool = copy.deepcopy(self.manifest)
        bad_tool["bundled_tools"][0]["language"] = "typescript"
        self.assertTrue(any("language" in e for e in validate_app_manifest(bad_tool, APP_DIR)))

        bad_runtime = copy.deepcopy(self.manifest)
        bad_runtime["bundled_tools"][0]["runtime"] = "bash"
        self.assertTrue(any("runtime" in e for e in validate_app_manifest(bad_runtime, APP_DIR)))

        bad_ext = copy.deepcopy(self.manifest)
        bad_ext["bundled_tools"][0]["entry"] = "tools/measure_throughput.py"
        self.assertTrue(any(".ts" in e for e in validate_app_manifest(bad_ext, APP_DIR)))

        bad_tmpl_field = copy.deepcopy(self.manifest)
        bad_tmpl_field["duty_templates"][0]["node_policy"] = "indicator_node"
        self.assertTrue(any("node_policy" in e for e in validate_app_manifest(bad_tmpl_field, APP_DIR)))

        bad_tmpl_path = copy.deepcopy(self.manifest)
        bad_tmpl_path["duty_templates"][0]["path"] = "duty_templates/does_not_exist.json"
        self.assertTrue(any("missing" in e for e in validate_app_manifest(bad_tmpl_path, APP_DIR)))

    def test_manifest_identity_and_effects(self) -> None:
        self.assertEqual(self.manifest["schema_version"], 1)
        self.assertEqual(self.manifest["id"], "aidash.reports")
        self.assertEqual(self.manifest["version"], "1.0.0")
        self.assertEqual(self.manifest["source"], "builtin")
        self.assertEqual(self.manifest["entry"], "server.ts")
        self.assertEqual(self.manifest["static_dir"], "static")

        expected_effects = [
            "records:read",
            "records:write",
            "aidash:tasks",
            "aidash:runs",
            "aidash:people",
            "aidash:duties",
            "aidash:decisions",
            "aidash:spend",
            "aidash:settings",
            "notify",
        ]
        self.assertEqual(self.manifest["declared_effects"], expected_effects)

    def test_no_graphql_files_in_package(self) -> None:
        graphql_files = [
            p.relative_to(APP_DIR)
            for p in APP_DIR.rglob("*")
            if p.suffix.lower() in {".graphql", ".gql", ".graphqls"}
        ]
        self.assertEqual(graphql_files, [])

    def test_bundled_tools_policy(self) -> None:
        tools = {t["name"]: t for t in self.manifest["bundled_tools"]}
        self.assertEqual(set(tools.keys()), {"report-router", "measure-throughput"})
        self.assertEqual(tools["report-router"]["runtime"], "deno")
        self.assertEqual(tools["measure-throughput"]["runtime"], "python")
        self.assertNotIn("records:write", tools["report-router"]["declared_effects"])

        for name, tool in tools.items():
            with self.subTest(tool=name):
                self.assertEqual(set(tool.keys()), BUNDLED_TOOL_FIELDS)
                self.assertTrue((APP_DIR / tool["entry"]).is_file())
                for eff in tool["declared_effects"]:
                    self.assertTrue(is_valid_declared_effect(eff), eff)

    def test_duty_templates_refs_and_files(self) -> None:
        refs = {t["id"]: t for t in self.manifest["duty_templates"]}
        self.assertEqual(set(refs.keys()), {"reports.measurement", "reports.follow"})

        self.assertEqual(refs["reports.measurement"]["version"], "1.0.0")
        self.assertEqual(refs["reports.follow"]["version"], "1.0.0")
        self.assertEqual(refs["reports.follow"]["router_script"], "tools/report_router.ts")

        meas_path = APP_DIR / refs["reports.measurement"]["path"]
        follow_path = APP_DIR / refs["reports.follow"]["path"]
        self.assertTrue(meas_path.is_file())
        self.assertTrue(follow_path.is_file())

        meas = json.loads(meas_path.read_text(encoding="utf-8"))
        self.assertEqual(meas["id"], "reports.measurement")
        self.assertEqual(meas["script_tool"], "aidash.reports.measure-throughput@1.0.0")
        self.assertEqual(meas["trigger"]["default_schedule"]["cron"], "0 3 * * *")
        self.assertEqual(meas["trigger"]["min_interval_minutes"], 15)
        self.assertIs(meas["uses_model"], False)

        follow = json.loads(follow_path.read_text(encoding="utf-8"))
        self.assertEqual(follow["id"], "reports.follow")
        self.assertEqual(follow["node_policy"], "tenant_default")
        self.assertEqual(follow["script_tool"], "aidash.reports.report-router@1.0.0")
        self.assertEqual(follow["delivery"], {"channel": "bell", "mail": False})
        self.assertIs(follow["uses_model"], False)
        duty_trigger = next(t for t in follow["triggers"] if t["kind"] == "duty_completed")
        self.assertEqual(duty_trigger["batching"]["min_minutes"], 1)
        self.assertEqual(duty_trigger["batching"]["max_minutes"], 10080)
        self.assertEqual(duty_trigger["batching"]["default_minutes"], 60)
        pace_trigger = next(t for t in follow["triggers"] if t["kind"] == "schedule")
        self.assertEqual(pace_trigger["default_pace_threshold_ratio"], 0.2)

    def test_cdn_dependencies_and_static_shell(self) -> None:
        deps = self.manifest["cdn_dependencies"]
        self.assertEqual({d["name"] for d in deps}, {"htmx.org", "htmx-ext-sse"})
        html = INDEX_HTML_PATH.read_text(encoding="utf-8")

        for dep in deps:
            self.assertIn(dep["url"], html)
            self.assertIn(dep["integrity"], html)

        self.assertIn('href="/_aidash/theme.css"', html)
        self.assertIn('src="/_aidash/bridge.js"', html)
        self.assertIn('src="/reports.js"', html)
        self.assertIn('hx-ext="sse"', html)
        self.assertIn('sse-connect="/_aidash/events"', html)
        self.assertIsNone(INLINE_HANDLER_RE.search(html))
        self.assertTrue(REPORTS_JS_PATH.is_file())

        css = STYLES_CSS_PATH.read_text(encoding="utf-8")
        for token in ("--background", "--foreground", "--surface", "--primary", "--border", "--b1", "--p"):
            self.assertIn(token, css)
        self.assertIn('[data-theme="light"]', css)
        self.assertIn('[data-theme="dark"]', css)

    def test_settings_schema_defaults_and_bounds(self) -> None:
        props = self.schema["properties"]
        self.assertEqual(props["limits"]["properties"]["tenant_kgi"]["default"], 3)
        self.assertEqual(props["limits"]["properties"]["node_kgi"]["default"], 3)
        self.assertEqual(props["limits"]["properties"]["duty_kpi"]["default"], 3)
        self.assertEqual(props["measurement_retention_months"]["default"], 13)

        self.assertEqual(
            validate_against_schema(
                {
                    "limits": {"tenant_kgi": 1, "node_kgi": 10, "duty_kpi": 3},
                    "measurement_retention_months": 60,
                    "default_follow_rules": {
                        "tenant_kgis": True,
                        "administered_node_kgis": True,
                        "requested_duties": False,
                        "default_batch_minutes": 60,
                        "default_pace_threshold_ratio": 0.2,
                    },
                },
                self.schema,
            ),
            [],
        )
        for bad in (
            {"limits": {"tenant_kgi": 0}},
            {"limits": {"node_kgi": 11}},
            {"limits": {"duty_kpi": 12}},
            {"measurement_retention_months": 0},
            {"measurement_retention_months": 61},
            {"unknown": True},
        ):
            with self.subTest(bad=bad):
                self.assertNotEqual(validate_against_schema(bad, self.schema), [])

    def test_measure_throughput_examples_and_edge_cases(self) -> None:
        tool = next(
            t for t in self.manifest["bundled_tools"] if t["name"] == "measure-throughput"
        )
        for example in MEASURE_EXAMPLE_TESTS:
            with self.subTest(example=example["name"]):
                proc = subprocess.run(
                    [sys.executable, "-I", str(MEASURE_TOOL_PATH)],
                    input=json.dumps(example["input"]),
                    text=True,
                    capture_output=True,
                    check=True,
                )
                actual = json.loads(proc.stdout)
                self.assertEqual(actual, example["expected_output"])
                self.assertEqual(
                    validate_against_schema(example["input"], tool["input_schema"]),
                    [],
                )
                self.assertEqual(
                    validate_against_schema(actual, MEASURE_OUTPUT_SCHEMA),
                    [],
                )

        # Latest aggregation picks chronologically latest completed task
        latest_proc = subprocess.run(
            [sys.executable, "-I", str(MEASURE_TOOL_PATH)],
            input=json.dumps(
                {
                    "indicator_id": "kgi-lat",
                    "node": "default",
                    "aggregation": "latest",
                    "unit": "ms",
                    "measured_at": "2026-12-19T03:00:00Z",
                    "tasks": [
                        {"id": "a", "status": "done", "value": 120, "completed_at": "2026-12-10T00:00:00Z"},
                        {"id": "b", "status": "done", "value": 95, "completed_at": "2026-12-15T00:00:00Z"},
                    ],
                }
            ),
            text=True,
            capture_output=True,
            check=True,
        )
        self.assertEqual(json.loads(latest_proc.stdout)["value"], 95)

        # Invalid aggregation exits non-zero with structured error
        bad_proc = subprocess.run(
            [sys.executable, "-I", str(MEASURE_TOOL_PATH)],
            input=json.dumps(
                {
                    "indicator_id": "kgi-bad",
                    "node": "default",
                    "aggregation": "median",
                    "measured_at": "2026-12-19T03:00:00Z",
                    "tasks": [],
                }
            ),
            text=True,
            capture_output=True,
            check=False,
        )
        self.assertNotEqual(bad_proc.returncode, 0)
        self.assertEqual(json.loads(bad_proc.stderr)["uses_model"], False)


if __name__ == "__main__":
    unittest.main()
