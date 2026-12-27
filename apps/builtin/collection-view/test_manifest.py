#!/usr/bin/env python3
"""Unit tests for the built-in Collection View app manifest and static shell."""

from __future__ import annotations

import json
import pathlib
import re
import unittest
from urllib.parse import urlparse

APP_DIR = pathlib.Path(__file__).resolve().parent
MANIFEST_PATH = APP_DIR / "app.json"
INDEX_HTML_PATH = APP_DIR / "static" / "index.html"
STYLES_CSS_PATH = APP_DIR / "static" / "styles.css"

ALLOWED_CDN_HOSTS = frozenset(
    {"cdn.jsdelivr.net", "unpkg.com", "cdnjs.cloudflare.com"}
)
ALLOWED_EFFECTS = frozenset({"records:read", "records:write", "notify", "events:emit"})
AIDASH_DATA_KINDS = frozenset(
    {"tasks", "runs", "drive", "people", "duties", "decisions", "spend", "settings"}
)
SRI_SHA384_RE = re.compile(r"^sha384-[A-Za-z0-9+/]{64}={0,2}$")
PINNED_VERSION_RE = re.compile(r"@\d+\.\d+\.\d+")


def _resolve_ref(root_schema: dict, schema: dict) -> dict:
    if "$ref" not in schema:
        return schema
    ref = schema["$ref"]
    if not ref.startswith("#/"):
        raise AssertionError(f"Unsupported $ref: {ref}")
    node = root_schema
    for part in ref[2:].split("/"):
        node = node[part]
    return node


def validate_against_schema(value, schema: dict, root_schema: dict, path: str = "$") -> list[str]:
    """Minimal Draft 2020-12 validator covering keywords used by app.json."""
    schema = _resolve_ref(root_schema, schema)
    errors: list[str] = []

    if "const" in schema and value != schema["const"]:
        return [f"{path}: expected const {schema['const']!r}, got {value!r}"]
    if "enum" in schema and value not in schema["enum"]:
        return [f"{path}: {value!r} not in enum {schema['enum']!r}"]

    if "oneOf" in schema:
        matches = sum(
            1 for branch in schema["oneOf"]
            if not validate_against_schema(value, branch, root_schema, path)
        )
        if matches != 1:
            errors.append(f"{path}: expected exactly 1 oneOf match, got {matches}")

    if "allOf" in schema:
        for branch in schema["allOf"]:
            errors.extend(validate_against_schema(value, branch, root_schema, path))

    if "if" in schema:
        cond_ok = not validate_against_schema(value, schema["if"], root_schema, path)
        if cond_ok and "then" in schema:
            errors.extend(validate_against_schema(value, schema["then"], root_schema, path))
        elif not cond_ok and "else" in schema:
            errors.extend(validate_against_schema(value, schema["else"], root_schema, path))

    expected_type = schema.get("type")
    if expected_type == "object" and not isinstance(value, dict):
        return errors + [f"{path}: expected object, got {type(value).__name__}"]
    if isinstance(value, dict):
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
                errors.extend(
                    validate_against_schema(value[key], prop_schema, root_schema, f"{path}.{key}")
                )
    if expected_type == "array":
        if not isinstance(value, list):
            return errors + [f"{path}: expected array, got {type(value).__name__}"]
        if "minItems" in schema and len(value) < schema["minItems"]:
            errors.append(f"{path}: len {len(value)} < minItems {schema['minItems']}")
        if "maxItems" in schema and len(value) > schema["maxItems"]:
            errors.append(f"{path}: len {len(value)} > maxItems {schema['maxItems']}")
        if "items" in schema:
            for idx, item in enumerate(value):
                errors.extend(
                    validate_against_schema(item, schema["items"], root_schema, f"{path}[{idx}]")
                )
    elif expected_type == "string":
        if not isinstance(value, str):
            return errors + [f"{path}: expected string, got {type(value).__name__}"]
        if "minLength" in schema and len(value) < schema["minLength"]:
            errors.append(f"{path}: len {len(value)} < minLength {schema['minLength']}")
        if "pattern" in schema and re.search(schema["pattern"], value) is None:
            errors.append(f"{path}: {value!r} does not match pattern {schema['pattern']!r}")
    elif expected_type == "integer":
        if isinstance(value, bool) or not isinstance(value, int):
            return errors + [f"{path}: expected integer, got {type(value).__name__}"]
        if "minimum" in schema and value < schema["minimum"]:
            errors.append(f"{path}: {value} < minimum {schema['minimum']}")
    elif expected_type == "boolean":
        if not isinstance(value, bool):
            return errors + [f"{path}: expected boolean, got {type(value).__name__}"]

    return errors


class CollectionViewManifestTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.manifest = json.loads(MANIFEST_PATH.read_text(encoding="utf-8"))
        cls.schema = cls.manifest["settings_schema"]

    def test_manifest_identity_and_effects(self) -> None:
        self.assertEqual(self.manifest["schema_version"], 1)
        self.assertEqual(self.manifest["id"], "aidash.collection-view")
        self.assertEqual(self.manifest["version"], "1.0.0")
        self.assertEqual(self.manifest["source"], "builtin")
        self.assertEqual(self.manifest["entry"], "server.ts")
        self.assertEqual(self.manifest["static_dir"], "static")
        self.assertNotIn("graphql", self.manifest)
        self.assertTrue((APP_DIR / self.manifest["entry"]).is_file())
        self.assertTrue((APP_DIR / self.manifest["static_dir"]).is_dir())

        effects = self.manifest["declared_effects"]
        self.assertEqual(effects, ["records:read", "records:write"])
        for effect in effects:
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

    def test_cdn_dependencies_pinned_and_sri_valid(self) -> None:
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

    def test_static_shell_loads_gateway_assets_and_sse(self) -> None:
        html = INDEX_HTML_PATH.read_text(encoding="utf-8")
        self.assertIn('href="/_aidash/theme.css"', html)
        self.assertIn('src="/_aidash/bridge.js"', html)
        self.assertIn('href="/styles.css"', html)
        self.assertIn('hx-ext="sse"', html)
        self.assertIn('/_aidash/bridge.js', html)
        self.assertIn('hx-trigger="load, aidash:data_change from:body', html)

        field_path_pattern = self.schema["$defs"]["fieldPath"]["pattern"]
        self.assertNotIn(r"\u00", field_path_pattern)
        self.assertIn(r"\x00-\x1f\x7f", field_path_pattern)
        self.assertIsNotNone(re.search(field_path_pattern, "amount.total"))
        self.assertIsNone(re.search(field_path_pattern, "bad\x00field"))

        css = STYLES_CSS_PATH.read_text(encoding="utf-8")
        for token in ("--background", "--foreground", "--surface", "--primary", "--border", "--b1", "--p"):
            self.assertIn(token, css)
        self.assertIn('[data-theme="light"]', css)
        self.assertIn('[data-theme="dark"]', css)

    def test_settings_schema_accepts_all_four_views(self) -> None:
        valid_samples = {
            "table": {
                "view": "table",
                "collection": "invoices",
                "fields": ["number", {"field": "amount.total", "label": "Total", "value_type": "number"}],
                "filter": {
                    "and": [
                        {"condition": {"field": "status", "value_type": "text", "op": "exact", "value": "open"}},
                        {"condition": {"field": "archived_at", "op": "isnull"}},
                    ]
                },
                "sort": [{"field": "amount.total", "value_type": "number", "direction": "desc"}],
                "page_size": 50,
            },
            "board": {
                "view": "board",
                "collection": "review-queue",
                "board": {
                    "column_field": "stage",
                    "columns": ["todo", "review", "done"],
                    "title_field": "title",
                    "subtitle_field": "owner",
                },
            },
            "form": {
                "view": "form",
                "collection": "experiments",
                "form": {
                    "title": "New Experiment",
                    "submit_label": "Record",
                    "fields": [
                        {"field": "name", "label": "Name", "value_type": "text", "required": True},
                        {"field": "score", "value_type": "number", "input_type": "number"},
                        {"field": "passed", "value_type": "boolean", "input_type": "checkbox"},
                    ],
                },
            },
            "aggregate": {
                "view": "aggregate",
                "collection": "ci-runs",
                "aggregate": {
                    "group_by": [{"field": "branch", "value_type": "text"}],
                    "aggregates": [
                        {"name": "runs", "op": "count"},
                        {"name": "avg_duration", "op": "avg", "field": "duration_ms", "value_type": "number"},
                    ],
                    "display": "bars",
                    "include_zero_skipped": False,
                },
            },
        }
        for name, sample in valid_samples.items():
            with self.subTest(view=name):
                errs = validate_against_schema(sample, self.schema, self.schema)
                self.assertEqual(errs, [])

    def test_settings_schema_rejects_invalid_configs(self) -> None:
        invalid_samples = [
            ("missing_board", {"view": "board", "collection": "items"}),
            ("missing_form", {"view": "form", "collection": "items"}),
            ("empty_form_fields", {"view": "form", "collection": "items", "form": {"fields": []}}),
            ("missing_aggregate", {"view": "aggregate", "collection": "items"}),
            (
                "avg_missing_value_type",
                {
                    "view": "aggregate",
                    "collection": "items",
                    "aggregate": {"aggregates": [{"name": "a", "op": "avg", "field": "score"}]},
                },
            ),
            ("bad_collection_name", {"view": "table", "collection": "Invalid Name"}),
            ("unknown_view", {"view": "calendar", "collection": "items"}),
            ("unexpected_property", {"view": "table", "collection": "items", "extra": True}),
        ]
        for label, sample in invalid_samples:
            with self.subTest(case=label):
                errs = validate_against_schema(sample, self.schema, self.schema)
                self.assertNotEqual(errs, [], f"expected errors for {label}")


if __name__ == "__main__":
    unittest.main()
