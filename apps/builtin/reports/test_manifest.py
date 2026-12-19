#!/usr/bin/env python3
"""Manifest, static-shell, and Python bundled tool tests for built-in Reports app (#1868)."""

from __future__ import annotations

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
SRI_SHA384_RE = re.compile(r"^sha384-[A-Za-z0-9+/]{64}={0,2}$")
PINNED_VERSION_RE = re.compile(r"@\d+\.\d+\.\d+")
INLINE_HANDLER_RE = re.compile(r"\son[a-z]+\s*=", re.IGNORECASE)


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

    def test_manifest_identity_and_effects(self) -> None:
        self.assertEqual(self.manifest["schema_version"], 1)
        self.assertEqual(self.manifest["id"], "aidash.reports")
        self.assertEqual(self.manifest["version"], "1.0.0")
        self.assertEqual(self.manifest["source"], "builtin")
        self.assertEqual(self.manifest["entry"], "server.ts")
        self.assertEqual(self.manifest["static_dir"], "static")
        self.assertNotIn("graphql", self.manifest)
        self.assertTrue((APP_DIR / self.manifest["entry"]).is_file())
        self.assertTrue((APP_DIR / self.manifest["static_dir"]).is_dir())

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
        for effect in self.manifest["declared_effects"]:
            self.assertFalse(effect.startswith("external:"))
            self.assertFalse(effect.startswith("agent:"))
            self.assertFalse(effect.startswith("model:"))
            ok = effect in ALLOWED_EFFECTS or (
                effect.startswith("aidash:") and effect.split(":", 1)[1] in AIDASH_DATA_KINDS
            )
            self.assertTrue(ok, f"unexpected effect: {effect}")

    def test_no_graphql_files_in_package(self) -> None:
        graphql_files = [
            p.relative_to(APP_DIR)
            for p in APP_DIR.rglob("*")
            if p.suffix.lower() in {".graphql", ".gql"}
        ]
        self.assertEqual(graphql_files, [])

    def test_bundled_tools_policy_and_no_model_or_shell(self) -> None:
        tools = {t["name"]: t for t in self.manifest["bundled_tools"]}
        self.assertEqual(set(tools.keys()), {"report-router", "measure-throughput"})

        for name, tool in tools.items():
            with self.subTest(tool=name):
                self.assertIn(tool["language"], {"typescript", "python"})
                self.assertNotIn(tool["language"], {"shell", "sh", "bash"})
                self.assertEqual(tool["replay"], "idempotent")
                self.assertIs(tool["uses_model"], False)
                self.assertTrue((APP_DIR / tool["entry"]).is_file())
                self.assertGreaterEqual(len(tool["example_tests"]), 1)
                for eff in tool["declared_effects"]:
                    self.assertFalse(eff.startswith("external:"), eff)
                    self.assertFalse(eff.startswith("agent:"), eff)
                    self.assertFalse(eff.startswith("model:"), eff)

        self.assertEqual(tools["report-router"]["language"], "typescript")
        self.assertEqual(tools["measure-throughput"]["language"], "python")
        self.assertNotIn("records:write", tools["report-router"]["declared_effects"])

    def test_duty_templates_contract(self) -> None:
        templates = {t["id"]: t for t in self.manifest["duty_templates"]}
        self.assertEqual(set(templates.keys()), {"reports.measurement", "reports.follow"})

        meas = templates["reports.measurement"]
        self.assertEqual(meas["script_tool"], "aidash.reports.measure-throughput@1.0.0")
        self.assertEqual(meas["trigger"]["default_schedule"]["cron"], "0 3 * * *")
        self.assertEqual(meas["trigger"]["min_interval_minutes"], 15)
        self.assertIs(meas["uses_model"], False)

        follow = templates["reports.follow"]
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
            parsed = urlparse(dep["url"])
            self.assertEqual(parsed.scheme, "https")
            self.assertIn(parsed.hostname, ALLOWED_CDN_HOSTS)
            self.assertRegex(dep["url"], PINNED_VERSION_RE)
            self.assertRegex(dep["integrity"], SRI_SHA384_RE)
            self.assertEqual(dep["crossorigin"], "anonymous")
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
        for example in tool["example_tests"]:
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
                    validate_against_schema(actual, tool["output_schema"]),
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
