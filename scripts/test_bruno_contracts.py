"""Regression checks for completeness and privacy of real-API evidence."""

import json
from collections import Counter
from contextlib import redirect_stderr, redirect_stdout
from copy import deepcopy
from io import StringIO
from pathlib import Path
import subprocess
import tempfile
import tomllib
import unittest
from unittest.mock import patch
from bruno_catalog import object_without_duplicates, pack, read_json, unpack
from bruno_contracts import CATALOG, inventory
from workload_fixture import prepare_services, issuer_environment

# The executable script uses a hyphen, so load its public evidence reducer explicitly.
import importlib.util

SPEC = importlib.util.spec_from_file_location(
    "bruno_api", Path(__file__).with_name("test-bruno-api.py")
)
API = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(API)

EXPORT_SPEC = importlib.util.spec_from_file_location(
    "bruno_export", Path(__file__).with_name("export-bruno-catalog.py")
)
EXPORT = importlib.util.module_from_spec(EXPORT_SPEC)
EXPORT_SPEC.loader.exec_module(EXPORT)


class NativeCatalogProjectionTests(unittest.TestCase):
    def test_registered_multi_method_wildcards_survive_without_public_operations(self):
        saved = "[INFO] /{<path:asset>} GET, HEAD frontend-asset -\n[INFO] /federation/internal POST internal -\n"
        metadata = [
            {"method": "GET", "path": "/{<path:asset>}", "name": "frontend-asset", "source": None,
             "json": False, "uuid_parameters": [], "query_parameters": []},
            {"method": "HEAD", "path": "/{<path:asset>}", "name": "frontend-asset-head", "source": None,
             "json": False, "uuid_parameters": [], "query_parameters": []},
            {"method": "POST", "path": "/federation/internal", "name": "internal", "source": "native-owner",
             "json": True, "uuid_parameters": [], "query_parameters": ["after"],
             "response": {"schema": {"type": "string"}, "definitions": {}}},
        ]
        projected = EXPORT.project(saved, {"paths": {}}, metadata)
        self.assertEqual(
            [(route["method"], route["path"], route["name"]) for route in projected],
            [("GET", "/{<path:asset>}", "frontend-asset"),
             ("HEAD", "/{<path:asset>}", "frontend-asset-head"),
             ("POST", "/federation/internal", "internal")],
        )
        self.assertTrue(projected[2]["json"])
        self.assertEqual(projected[2]["query_parameters"], ["after"])
        self.assertNotIn("response", projected[2])
        self.assertNotIn("responses", projected[2])
        reordered = EXPORT.project(saved, {"paths": {}}, list(reversed(metadata)))
        self.assertEqual(
            [(route["method"], route["path"], route["name"]) for route in reordered],
            [("POST", "/federation/internal", "internal"),
             ("HEAD", "/{<path:asset>}", "frontend-asset-head"),
             ("GET", "/{<path:asset>}", "frontend-asset")],
        )

    def typed_inputs(self):
        # Small saved-native-shaped documents. Response and request definitions
        # intentionally differ; no expected value is produced by the projector.
        document = {
            "paths": {"/api/records/{id}": {"post": {
                "operationId": "create-record",
                "parameters": [
                    {"in": "path", "name": "id", "schema": {"type": "string", "format": "uuid"}},
                    {"in": "query", "name": "include_deleted", "schema": {"type": "boolean"}},
                ],
                "requestBody": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Request_Record"}}}},
                "responses": {
                    "200": {"content": {"application/json": {"schema": {"type": "string"}}}},
                    "201": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Record"}}}},
                },
            }}},
            "components": {"schemas": {
                "Request_Record": {"type": "object", "properties": {"label": {"type": "string"}}},
                "Record": {"type": "object", "required": ["state", "link"], "properties": {
                    "state": {"type": "string", "enum": ["live", "deleted"]},
                    "link": {"$ref": "#/components/schemas/Link"},
                }},
                "Link": {"type": "object", "properties": {"next": {"$ref": "#/components/schemas/Record"}}},
                "Unused": {"type": "string"},
            }},
        }
        metadata = [{"method": "POST", "path": "/api/records/{id}", "name": "create-record",
                     "source": "reviewed-owner", "json": False, "uuid_parameters": [], "query_parameters": [],
                     "response": {"schema": {"type": "boolean"}, "definitions": {}}}]
        return "[INFO] /api/records/{id} POST create-record -", document, metadata

    def test_native_response_status_and_recursive_reference_closure_are_preserved(self):
        saved, document, metadata = self.typed_inputs()
        original = deepcopy(document)
        route, = EXPORT.project(saved, document, metadata)
        self.assertTrue(route["json"])
        self.assertEqual(route["uuid_parameters"], ["id"])
        self.assertEqual(route["query_parameters"], ["include_deleted"])
        self.assertEqual(route["responses"]["200"], {"schema": {"type": "string"}, "definitions": {}})
        response = route["responses"]["201"]
        self.assertEqual(response["schema"], {"$ref": "#/components/schemas/Record"})
        self.assertEqual(set(response["definitions"]), {"Record", "Link"})
        self.assertEqual(response["definitions"]["Record"]["required"], ["state", "link"])
        self.assertEqual(response["definitions"]["Link"]["properties"]["next"], {"$ref": "#/components/schemas/Record"})
        self.assertEqual(document, original)
        self.assertNotIn("response", route)

    def test_invalid_or_ambiguous_native_inputs_fail_explicitly(self):
        saved, document, metadata = self.typed_inputs()
        for bad in ("[INFO] no routes", saved + "\n" + saved,
                    "[INFO] /api/records/{id} ALL create-record -",
                    "[INFO] /api/records/{id} POST, POST create-record -"):
            with self.subTest(inventory=bad), self.assertRaises(ValueError):
                EXPORT.project(bad, document, metadata)
        with self.assertRaisesRegex(ValueError, "unannotated"):
            EXPORT.project(saved, document, [])
        with self.assertRaisesRegex(ValueError, "duplicate reviewed"):
            EXPORT.project(saved, document, metadata + metadata)
        unknown_ref = deepcopy(document)
        unknown_ref["components"]["schemas"].pop("Link")
        with self.assertRaisesRegex(ValueError, "unresolved native reference"):
            EXPORT.project(saved, unknown_ref, metadata)
        unknown_input = deepcopy(document)
        unknown_input["components"]["schemas"].pop("Request_Record")
        with self.assertRaisesRegex(ValueError, "unresolved native reference"):
            EXPORT.project(saved, unknown_input, metadata)
        duplicate_operation = deepcopy(document)
        duplicate_operation["paths"]["/api/records/{id}"]["POST"] = {"operationId": "create-record"}
        with self.assertRaisesRegex(ValueError, "ambiguous native operation"):
            EXPORT.project(saved, duplicate_operation, metadata)
        wrong_name = deepcopy(document)
        wrong_name["paths"]["/api/records/{id}"]["post"]["operationId"] = "different-handler"
        with self.assertRaisesRegex(ValueError, "operationId differs"):
            EXPORT.project(saved, wrong_name, metadata)
        extra_operation = deepcopy(document)
        extra_operation["paths"]["/api/extra"] = {"get": {"operationId": "extra"}}
        with self.assertRaisesRegex(ValueError, "absent from native inventory"):
            EXPORT.project(saved, extra_operation, metadata)
        with self.assertRaisesRegex(ValueError, "duplicate JSON key"):
            json.loads('{"paths":{},"paths":{}}', object_pairs_hook=object_without_duplicates)

    def test_known_addition_still_requires_the_exact_native_identity(self):
        path = "/api/tenants/{tenant}/nodes/{node}/default"
        restore = "/api/tenants/{tenant}/nodes/{node}/restore"
        saved = ("[INFO] " + restore + " POST tenant-node-restore -\n"
                 "[INFO] " + path + " POST tenant-node-default -\n"
                 "[INFO] /health GET health -\n")
        document = {"paths": {
            path: {"post": {"operationId": "tenant-node-default", "responses": {}}},
            restore: {"post": {"operationId": "tenant-node-restore", "responses": {}}},
        }}
        metadata = [
            {"method": "GET", "path": "/health", "name": "health", "source": "reviewed-owner",
             "json": False, "uuid_parameters": [], "query_parameters": []},
            {"method": "DELETE", "path": "/removed", "name": "removed", "source": "old-owner",
             "json": False, "uuid_parameters": [], "query_parameters": []},
        ]
        projected = EXPORT.project(saved, document, metadata)
        self.assertEqual([(route["method"], route["path"]) for route in projected],
                         [("GET", "/health"), ("POST", path), ("POST", restore)])
        route = projected[1]
        self.assertEqual((route["method"], route["path"], route["name"]),
                         ("POST", path, "tenant-node-default"))
        self.assertEqual(route["source"], "server/src/apps/identity/views/nodes.rs")
        self.assertNotIn("expected_status", route)
        with self.assertRaisesRegex(ValueError, "unannotated"):
            EXPORT.project(saved.replace("tenant-node-default", "unknown-default"), document, metadata)

    def test_memory_typed_routes_never_fall_back_to_reviewed_transport_metadata(self):
        committed = {(r["method"], r["path"]): r for r in unpack(read_json(CATALOG))}
        for (method, path), (name, source) in EXPORT.MEMORY_TYPED.items():
            with self.subTest(path=path, method=method):
                actual = committed[method, path]
                self.assertEqual((actual["name"], actual["source"]), (name, source))
                self.assertTrue(actual["responses"]["200"]["schema"])
                saved = f"[INFO] {path} {method} {name} -\n"
                reviewed = [{"method": method, "path": path, "name": name, "source": source,
                             "json": False, "uuid_parameters": [], "query_parameters": []}]
                for metadata in ([], reviewed):
                    with self.assertRaisesRegex(ValueError, "typed Memory operation missing"):
                        EXPORT.project(saved, {"paths": {}}, metadata)
                    doc = {"paths": {path: {method.lower(): {"operationId": name, "responses": {}}}}}
                    with self.assertRaisesRegex(ValueError, "typed Memory response missing"):
                        EXPORT.project(saved, doc, metadata)
                    doc["paths"][path][method.lower()]["responses"]["200"] = {
                        "content": {"application/json": {"schema": {"type": "object"}}}
                    }
                    route, = EXPORT.project(saved, doc, metadata)
                    self.assertEqual(route["source"], source)
                    self.assertIn("200", route["responses"])

    def test_thread_list_is_owned_by_the_workspaces_app(self):
        path = "/api/threads"
        saved = "[INFO] /api/threads GET thread-list -"
        document = {"paths": {path: {"get": {"operationId": "thread-list", "responses": {},
                    "parameters": [{"in": "query", "name": "node"}, {"in": "query", "name": "cursor"}]}}}}
        route, = EXPORT.project(saved, document, [])
        self.assertEqual(route["source"], "server/src/apps/workspaces/views/management.rs")
        self.assertEqual(route["name"], "thread-list")
        self.assertEqual(route["query_parameters"], ["cursor", "node"])

    def test_script_data_flows_routes_match_the_native_handler_names(self):
        path = "/api/registry/{id}/{version}/script/data-flows"
        saved = (
            f"[INFO] {path} GET script-tool-data-flows -\n"
            f"[INFO] {path} PUT script-tool-data-flow-decide -\n"
        )
        document = {
            "paths": {
                path: {
                    "get": {
                        "operationId": "script-tool-data-flows",
                        "parameters": [
                            {"in": "path", "name": "id", "schema": {"type": "string"}},
                            {"in": "path", "name": "version", "schema": {"type": "string"}},
                            {"in": "query", "name": "node", "schema": {"type": ["string", "null"]}},
                        ],
                        "responses": {
                            "200": {
                                "content": {
                                    "application/json": {
                                        "schema": {"$ref": "#/components/schemas/ScriptDataFlowsResponse"}
                                    }
                                }
                            }
                        },
                    },
                    "put": {
                        "operationId": "script-tool-data-flow-decide",
                        "parameters": [
                            {"in": "path", "name": "id", "schema": {"type": "string"}},
                            {"in": "path", "name": "version", "schema": {"type": "string"}},
                        ],
                        "requestBody": {
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/Request_DecideDataFlowRequest"}
                                }
                            }
                        },
                        "responses": {"204": {}},
                    },
                }
            },
            "components": {
                "schemas": {
                    "ScriptDataFlowsResponse": {"type": "object"},
                    "Request_DecideDataFlowRequest": {"type": "object"},
                }
            },
        }
        get_route, put_route = EXPORT.project(saved, document, [])
        self.assertEqual(
            (get_route["method"], get_route["name"], get_route["source"], get_route["json"], get_route["query_parameters"]),
            ("GET", "script-tool-data-flows", "server/src/apps/registry/views/script_tools.rs", False, ["node"]),
        )
        self.assertIn("200", get_route["responses"])
        self.assertEqual(
            (put_route["method"], put_route["name"], put_route["source"], put_route["json"], put_route["query_parameters"]),
            ("PUT", "script-tool-data-flow-decide", "server/src/apps/registry/views/script_tools.rs", True, []),
        )
        self.assertNotIn("responses", put_route)
        with self.assertRaisesRegex(ValueError, "unannotated"):
            EXPORT.project(
                saved.replace("script-tool-data-flow-decide", "script-tool-data-flows-set"),
                document,
                [],
            )

    def test_legacy_name_migration_requires_both_native_exports_to_agree(self):
        path = "/api/tasks/{task}/remote-grants/{grant}/human-requests/answer"
        metadata = [{"method": "POST", "path": path, "name": "remote-human-answer", "source": "reviewed-owner"}]
        saved = "[INFO] " + path + " POST remote_human_answer -"
        document = {"paths": {path: {"post": {"operationId": "remote_human_answer"}}}}
        route, = EXPORT.project(saved, document, metadata)
        self.assertEqual(route["name"], "remote_human_answer")
        self.assertEqual(route["source"], "reviewed-owner")
        with self.assertRaisesRegex(ValueError, "operationId differs"):
            EXPORT.project(saved, {"paths": {path: {"post": {"operationId": "remote-human-answer"}}}}, metadata)
        with self.assertRaisesRegex(ValueError, "operation name differs"):
            EXPORT.project(saved.replace("remote_human_answer", "unknown_answer"), document, metadata)

    def test_catalog_shares_bodies_and_preserves_response_local_names(self):
        recursive = {"properties": {"next": {"$ref": "#/components/schemas/Node"}}}
        routes = [
            {"responses": {"200": {"definitions": {"Node": recursive, "Alias": recursive}},
                           "409": {"definitions": {"Node": {"default": None}}}}},
            {"responses": {"200": {"definitions": {"Node": {}}}}},
            {"name": "no-body"},
        ]
        original = deepcopy(routes)
        catalog = pack(routes)
        self.assertEqual(routes, original)
        self.assertEqual(len(catalog["definitions"]), 3)
        self.assertEqual(unpack(catalog), original)
        self.assertEqual(pack(unpack(catalog)), catalog)

    def test_catalog_follows_only_each_responses_reachable_components(self):
        root = {"$ref": "#/components/schemas/Node"}
        leaf = {"$ref": "#/components/schemas/Part~1A~0"}
        node = {"properties": {"next": root, "part": leaf}}
        text = {"type": "string"}
        routes = [{"responses": {
            "200": {"schema": root, "definitions": {"Node": node, "Part/A~": text}},
            "201": {"schema": leaf, "definitions": {"Part/A~": text}},
            "202": {"schema": text, "definitions": {}},
        }}]
        original = deepcopy(routes)
        catalog = pack(routes)
        self.assertEqual(routes, original)
        self.assertEqual(set(catalog["components"]), {"Node", "Part/A~"})
        self.assertEqual(catalog["routes"][0]["responses"]["200"], {"schema": root})
        result = unpack(catalog)
        self.assertEqual(result, original)
        self.assertEqual(pack(result), catalog)
        result[0]["responses"]["200"]["definitions"]["Part/A~"]["type"] = "integer"
        self.assertEqual(result[0]["responses"]["201"]["definitions"]["Part/A~"], text)
        self.assertEqual(unpack(catalog), original)

        for names in ({}, {"Node": "missing"}, {**catalog["components"], "Unused": catalog["components"]["Node"]}):
            with self.subTest(names=names), self.assertRaises(ValueError):
                unpack({**catalog, "components": names})
        with self.assertRaises(ValueError):
            unpack({**catalog, "routes": routes})

    def test_catalog_keeps_local_names_when_same_reference_has_distinct_meanings(self):
        root = {"$ref": "#/components/schemas/Body"}
        routes = [{"responses": {
            "200": {"schema": root, "definitions": {"Body": {"default": False}}},
            "201": {"schema": root, "definitions": {"Body": {"default": 0}}},
        }}]
        catalog = pack(routes)
        self.assertNotIn("components", catalog)
        self.assertEqual(json.dumps(unpack(catalog), sort_keys=True), json.dumps(routes, sort_keys=True))
        local = [{"responses": {"200": {"schema": root, "definitions": {"Body": {}, "Extra": {}}}}}]
        self.assertEqual(unpack(pack(local)), local)

    def test_rendered_contracts_use_stable_key_order(self):
        import shutil
        import bruno_contracts as renderer

        with tempfile.TemporaryDirectory() as tmp:
            collection = Path(tmp)
            shutil.copytree(renderer.COLLECTION / "journeys", collection / "journeys")
            with patch.multiple(renderer, COLLECTION=collection, MANIFEST=collection / "scenarios.json"):
                renderer.render()
            checked = 0
            for request in sorted((collection / "contracts").glob("*.bru")):
                _, marker, payload = request.read_text().partition("const contract=")
                if marker:
                    contract, end = json.JSONDecoder().raw_decode(payload)
                    expected = json.dumps(contract, sort_keys=True, separators=(",", ":"))
                    self.assertEqual(payload[:end], expected, request.name)
                    checked += 1
            self.assertGreater(checked, 0)

    def test_catalog_rejects_stale_missing_or_tampered_definitions(self):
        catalog = pack([{"responses": {"200": {"definitions": {"Body": {"type": "string"}}}}}])
        key, = catalog["definitions"]
        for broken in ({}, {key: {"type": "array"}}, {"unknown": None}):
            with self.subTest(broken=broken), self.assertRaises(ValueError):
                unpack({**catalog, "definitions": broken})
        with self.assertRaises(ValueError):
            unpack({**catalog, "routes": []})
        with self.assertRaises(ValueError):
            unpack({**catalog, "extra": []})
        with self.assertRaises(ValueError):
            unpack(catalog["routes"])

    def test_cli_check_allows_formatting_but_rejects_changed_native_structure(self):
        route = {"method": "GET", "path": "/health", "name": "health", "source": "reviewed-owner",
                 "json": False, "uuid_parameters": [], "query_parameters": []}
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            (root / "showurls").write_text("[INFO] /health GET health -\n")
            (root / "openapi.json").write_text('{"paths":{}}')
            (root / "metadata.json").write_text(json.dumps([route]))
            expected = root / "catalog.json"
            expected.write_text(json.dumps(pack([route]), indent=4) + "\n")
            argv = ["export-bruno-catalog.py", "--showurls", str(root / "showurls"),
                    "--openapi", str(root / "openapi.json"), "--metadata", str(root / "metadata.json"),
                    "--check", str(expected)]
            before = expected.read_bytes()
            with patch("sys.argv", argv), redirect_stdout(StringIO()):
                EXPORT.main()
            self.assertEqual(expected.read_bytes(), before, "check mode never writes")
            expected.write_text(json.dumps([route]))
            with patch("sys.argv", argv), redirect_stderr(StringIO()), self.assertRaises(SystemExit):
                EXPORT.main()
            for _ in range(2):
                with patch("sys.argv", [*argv[:-2], "--output", str(expected)]), redirect_stdout(StringIO()):
                    EXPORT.main()
                self.assertEqual(json.loads(expected.read_text()), json.loads(before))
                (root / "metadata.json").write_bytes(expected.read_bytes())
            with patch("sys.argv", argv), redirect_stdout(StringIO()):
                EXPORT.main()
            for changed in (True, 0):
                expected.write_text(json.dumps(pack([{**route, "json": changed}])))
                with self.subTest(changed=changed), patch("sys.argv", argv), redirect_stderr(StringIO()):
                    with self.assertRaises(SystemExit) as failure:
                        EXPORT.main()
                    self.assertEqual(failure.exception.code, 1)


class ContractEvidenceTests(unittest.TestCase):
    def test_disposable_service_certificates_and_process_issuer(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "fixture"
            prepare_services(root)
            for role in ("postgres", "nats"):
                material = root / role
                self.assertFalse((material / "root.key").exists())
                pem = (material / "tls.crt").read_bytes()
                boundary = b"-----END CERTIFICATE-----\n"
                leaf, issuer = pem.split(boundary, 1)
                (Path(tmp) / "leaf.pem").write_bytes(leaf + boundary)
                (Path(tmp) / "issuer.pem").write_bytes(issuer)
                subprocess.run(["openssl", "verify", "-verify_ip", "127.0.0.1", "-CAfile", root / "ca.pem",
                                "-untrusted", Path(tmp) / "issuer.pem", Path(tmp) / "leaf.pem"],
                               capture_output=True, check=True)
            env = issuer_environment(root, Path(tmp) / "server")
            descriptor = json.loads(Path(env["AIDASH_WORKLOAD_ISSUER_FILE"]).read_text())
            self.assertEqual(descriptor["root_key"]["file"], str(root / "root.key"))
            with self.assertRaises(ValueError):
                prepare_services(root)

    def test_missing_store_scenarios_use_a_storeless_self_hosted_deployment(self):
        example = tomllib.loads((API.ROOT / "server/settings/base.example.toml").read_text())
        self.assertEqual(example["deployment"]["offering"], "self-hosted")
        self.assertEqual(example.pop("provider_credentials")["store"]["kind"], "postgres")
        self.assertEqual(tomllib.loads(API.bruno_base_settings()), example)

    def test_inventory_failure_reports_exact_missing_and_extra_multiplicities(self):
        self.assertEqual(
            API.inventory_difference(
                Counter({("GET", "/retained"): 1, ("HEAD", "/asset"): 1}),
                Counter({("GET", "/retained"): 1, ("POST", "/new"): 2}),
            ),
            {"missing_from_native": [{"method": "HEAD", "path": "/asset", "count": 1}],
             "extra_in_native": [{"method": "POST", "path": "/new", "count": 2}]},
        )

    def test_native_inventory_retains_methods_and_wildcards(self):
        actual = inventory(
            "[INFO] /api/tasks GET task-list -\n[INFO] /{<path:asset>} GET, HEAD frontend -\n[INFO] Total: 3"
        )
        self.assertEqual(
            dict(actual),
            {
                ("GET", "/api/tasks"): 1,
                ("GET", "/{<path:asset>}"): 1,
                ("HEAD", "/{<path:asset>}"): 1,
            },
        )

    def evidence(self, duplicate=False, skipped=False, missing_check=False):
        scenarios = [
            {
                "name": f"case-{endpoint}-{scenario}",
                "endpoint": f"GET /endpoint-{endpoint}",
                "required_checks": ["response contract"],
            }
            for endpoint in range(273)
            for scenario in range(3)
        ]
        results = [
            {
                "name": case["name"],
                "response": {
                    "status": 200,
                    "headers": {"Authorization": "private-value"},
                    "data": "private-value",
                },
                "testResults": [{"description": "response contract", "status": "pass"}],
            }
            for case in scenarios
        ]
        if duplicate:
            results[-1] = results[0].copy()
        if skipped:
            results[0]["skipped"] = True
        if missing_check:
            scenarios[0]["required_checks"].append("mutation preserved state")
        with tempfile.TemporaryDirectory(dir="/tmp") as directory:
            path = Path(directory) / "report.json"
            path.write_text(json.dumps([{"results": results}]))
            return API.summarize(path, [case["name"] for case in scenarios], scenarios)

    def test_complete_evidence_requires_every_scenario_exactly_once(self):
        self.assertTrue(self.evidence()["passed"])
        self.assertFalse(self.evidence(duplicate=True)["complete"])
        self.assertFalse(self.evidence(skipped=True)["passed"])
        self.assertFalse(self.evidence(missing_check=True)["passed"])

    def test_published_evidence_never_retains_response_values(self):
        self.assertNotIn("private-value", json.dumps(self.evidence()))


if __name__ == "__main__":
    unittest.main()
