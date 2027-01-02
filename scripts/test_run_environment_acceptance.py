#!/usr/bin/env python3
"""Unit and local integration tests for ADR 0295 S7 acceptance harness & fixtures.

Exercises real local HTTP servers (`s3_fixture.py`, `run_environment_model.py`),
real Node.js ACP JSON-RPC (`runner/acp/fixture-agent.cjs`), real PNG/PPTX/PDF/ELF
verification logic, and report/exit-code contracts without launching a Kubernetes cluster.
"""

from __future__ import annotations

import io
import json
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.request
import zipfile

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ROOT / "scripts"
if str(SCRIPTS) not in sys.path:
    sys.path.insert(0, str(SCRIPTS))

import run_environment_acceptance as acceptance  # noqa: E402
from run_environment_model import EnvironmentModel, parse_directives  # noqa: E402
from s3_fixture import S3FixtureServer  # noqa: E402


def _http(
    url: str,
    *,
    method: str = "GET",
    data: bytes | None = None,
    headers: dict[str, str] | None = None,
) -> tuple[int, dict[str, str], bytes]:
    req = urllib.request.Request(url, data=data, headers=headers or {}, method=method)
    try:
        with urllib.request.urlopen(req, timeout=10) as resp:
            return resp.status, dict(resp.headers.items()), resp.read()
    except urllib.error.HTTPError as err:
        return err.code, dict(err.headers.items()), err.read()


def _minimal_pptx(titles: list[str], *, include_pictures: bool = True, body_texts: list[str] | None = None) -> bytes:
    """Build a valid OOXML `.pptx` zip archive containing the requested slides."""
    buf = io.BytesIO()
    with zipfile.ZipFile(buf, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        zf.writestr("[Content_Types].xml", '<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"/>')
        for idx, title in enumerate(titles, start=1):
            body = body_texts[idx - 1] if body_texts else f"Body {idx}"
            pic_xml = "<p:pic><p:nvPicPr/></p:pic>" if include_pictures else ""
            slide_xml = (
                '<?xml version="1.0" encoding="UTF-8"?>'
                '<p:sld xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" '
                'xmlns:p="http://schemas.openxmlformats.org/presentationml/2006/main">'
                "<p:cSld><p:spTree>"
                '<p:sp><p:nvSpPr><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>'
                f"<p:txBody><a:p><a:r><a:t>{title}</a:t></a:r></a:p></p:txBody></p:sp>"
                "<p:sp><p:nvSpPr><p:nvPr/></p:nvSpPr>"
                f"<p:txBody><a:p><a:r><a:t>{body}</a:t></a:r></a:p></p:txBody></p:sp>"
                f"{pic_xml}"
                "</p:spTree></p:cSld></p:sld>"
            )
            zf.writestr(f"ppt/slides/slide{idx}.xml", slide_xml.encode("utf-8"))
    return buf.getvalue()


class ReportAndExitCodeTests(unittest.TestCase):
    def test_exit_codes_follow_contract(self):
        passing = acceptance.build_report(
            mode="scripted",
            engine="scripted",
            auth="none",
            git_sha="deadbeef",
            dirty=False,
            results=[
                {"id": "AC2", "status": "passed", "reason": "ok", "evidence": {}},
                {"id": "AC8", "status": "not_run", "reason": "live-only", "evidence": {}},
            ],
        )
        self.assertEqual(acceptance.report_exit_code(passing), 0)
        self.assertEqual(acceptance.report_exit_code(passing, ["AC2"]), 0)
        # Explicitly requesting a not_run AC must exit 2.
        self.assertEqual(acceptance.report_exit_code(passing, ["AC8"]), 2)
        self.assertEqual(acceptance.report_exit_code(passing, ["AC2", "AC8"]), 2)
        self.assertEqual(acceptance.report_exit_code(passing, ["AC99"]), 2)

        failing = acceptance.build_report(
            mode="scripted",
            engine="scripted",
            auth="none",
            git_sha="deadbeef",
            dirty=True,
            results=[
                {"id": "AC2", "status": "failed", "reason": "boom", "evidence": {}},
                {"id": "AC8", "status": "not_run", "reason": "live-only", "evidence": {}},
            ],
        )
        # Failures always take precedence and exit 1.
        self.assertEqual(acceptance.report_exit_code(failing), 1)
        self.assertEqual(acceptance.report_exit_code(failing, ["AC8"]), 1)

    def test_write_report_persists_expected_schema(self):
        with tempfile.TemporaryDirectory() as td:
            report = acceptance.build_report(
                mode="live",
                engine="claude_code",
                auth="subscription",
                git_sha="abc1234",
                dirty=False,
                results=[{"id": "AC1", "status": "passed", "reason": "disabled", "evidence": {"http": 403}}],
            )
            path = acceptance.write_report(Path(td) / "run-1", report)
            loaded = json.loads(path.read_text())
            self.assertEqual(loaded["git_sha"], "abc1234")
            self.assertFalse(loaded["dirty"])
            self.assertEqual(loaded["mode"], "live")
            self.assertEqual(loaded["engine"], "claude_code")
            self.assertEqual(loaded["auth"], "subscription")
            self.assertEqual(loaded["results"][0]["reason"], "disabled")


class S3FixtureServerTests(unittest.TestCase):
    def test_put_get_list_delete_and_fault_injection(self):
        with S3FixtureServer(("127.0.0.1", 0)) as s3:
            base = s3.endpoint
            status, _, body = _http(f"{base}/_health")
            self.assertEqual(status, 200)
            self.assertEqual(json.loads(body), {"ok": True})

            # Normal PUT + GET + HEAD + If-None-Match precondition + ListObjectsV2.
            payload = b"checkpoint-archive-bytes-0123456789"
            status, headers, _ = _http(f"{base}/bucket/runs/r1/cp1.tar", method="PUT", data=payload)
            self.assertEqual(status, 200)
            self.assertIn("ETag", headers)

            status, _, got = _http(f"{base}/bucket/runs/r1/cp1.tar")
            self.assertEqual(status, 200)
            self.assertEqual(got, payload)

            status, _, _ = _http(
                f"{base}/bucket/runs/r1/cp1.tar",
                method="PUT",
                data=b"duplicate",
                headers={"If-None-Match": "*"},
            )
            self.assertEqual(status, 412)

            status, _, listed = _http(f"{base}/bucket?list-type=2&prefix=runs/r1/")
            self.assertEqual(status, 200)
            self.assertIn(b"runs/r1/cp1.tar", listed)

            # Inject counted 503 on PUT for prefix `runs/r2/`: fails twice, succeeds on third.
            status, _, _ = _http(
                f"{base}/_faults",
                method="POST",
                data=json.dumps({"op": "put", "prefix": "runs/r2/", "mode": "503", "count": 2}).encode(),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 201)
            for _ in range(2):
                st, _, _ = _http(f"{base}/bucket/runs/r2/a.tar", method="PUT", data=payload)
                self.assertEqual(st, 503)
            # Unrelated prefix is unaffected.
            st, _, _ = _http(f"{base}/bucket/runs/r1/other.tar", method="PUT", data=payload)
            self.assertEqual(st, 200)
            # Third attempt succeeds after count exhausted.
            st, _, _ = _http(f"{base}/bucket/runs/r2/a.tar", method="PUT", data=payload)
            self.assertEqual(st, 200)

            # Inject GET `truncate` and `flip` faults.
            _http(
                f"{base}/_faults",
                method="POST",
                data=json.dumps({"op": "get", "prefix": "runs/r2/", "mode": "truncate", "count": 1}).encode(),
                headers={"Content-Type": "application/json"},
            )
            st, _, trunc = _http(f"{base}/bucket/runs/r2/a.tar")
            self.assertEqual(st, 200)
            self.assertLess(len(trunc), len(payload))

            _http(
                f"{base}/_faults",
                method="POST",
                data=json.dumps({"op": "get", "prefix": "runs/r2/", "mode": "flip", "count": 1}).encode(),
                headers={"Content-Type": "application/json"},
            )
            st, _, flipped = _http(f"{base}/bucket/runs/r2/a.tar")
            self.assertEqual(st, 200)
            self.assertEqual(len(flipped), len(payload))
            self.assertNotEqual(flipped, payload)

            # Clear faults restores clean GET.
            st, _, cleared = _http(f"{base}/_faults", method="DELETE")
            self.assertEqual(st, 200)
            self.assertGreaterEqual(json.loads(cleared)["cleared"], 1)
            st, _, clean = _http(f"{base}/bucket/runs/r2/a.tar")
            self.assertEqual(clean, payload)

            # Direct corruption endpoint mutates stored object for AC20 tests.
            st, _, _ = _http(
                f"{base}/_corrupt",
                method="POST",
                data=json.dumps({"bucket": "bucket", "key": "runs/r2/a.tar", "mode": "flip"}).encode(),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            st, _, damaged = _http(f"{base}/bucket/runs/r2/a.tar")
            self.assertNotEqual(damaged, payload)


class EnvironmentModelTests(unittest.TestCase):
    def _chat_body(self, system: str, messages: list[dict]) -> bytes:
        return json.dumps({
            "model": "scripted",
            "messages": [{"role": "system", "content": system}, *messages],
        }).encode()

    def _task_msg(self, goal: str) -> dict:
        return {
            "role": "user",
            "content": json.dumps({"source": "task", "content": {"goal": goal}}),
        }

    def _tool_done(self, call_id: str, data: dict) -> dict:
        return {
            "role": "tool",
            "tool_call_id": call_id,
            "content": json.dumps({"content": {"status": "done", "data": data}}),
        }

    def test_scenario_responses_and_hold_release(self):
        self.assertEqual(parse_directives("SCENARIO:ac9_reuse\nNONCE:n1\nPARAM:mb=40"), ("ac9_reuse", "n1", {"mb": "40"}))

        with EnvironmentModel(("127.0.0.1", 0)) as model:
            # AC8 image inspection emits file_read(as="image").
            st, _, raw = _http(
                f"{model.origin}/v1/chat/completions",
                method="POST",
                data=self._chat_body(
                    "Work as an equal peer",
                    [self._task_msg("SCENARIO:ac8_image_inspect\nNONCE:vis1\nPARAM:image=slide-2.png")],
                ),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            call = json.loads(raw)["choices"][0]["message"]["tool_calls"][0]
            self.assertEqual(call["function"]["name"], "file_read")
            self.assertEqual(json.loads(call["function"]["arguments"]), {"path": "slide-2.png", "as": "image"})

            # AC9 HOLD step blocks until POST /release and exposes holding=True on GET /status.
            _http(f"{model.origin}/reset", method="POST", data=b"{}")
            response_holder: list[tuple[int, bytes]] = []

            def request_held_step():
                code, _, body = _http(
                    f"{model.origin}/v1/chat/completions",
                    method="POST",
                    data=self._chat_body(
                        "Work as an equal peer",
                        [
                            self._task_msg("SCENARIO:ac9_reuse\nNONCE:reuse1"),
                            self._tool_done("prep", {"exit_code": 0}),
                        ],
                    ),
                    headers={"Content-Type": "application/json"},
                )
                response_holder.append((code, body))

            worker = threading.Thread(target=request_held_step, daemon=True)
            worker.start()

            # Wait until /status reports holding=True.
            for _ in range(100):
                _, _, st_raw = _http(f"{model.origin}/status")
                status_payload = json.loads(st_raw)
                if status_payload["holding"]:
                    break
                threading.Event().wait(0.05)
            self.assertTrue(status_payload["holding"])
            self.assertEqual(status_payload["scenario"], "ac9_reuse")
            self.assertEqual(status_payload["step"], "hold_reuse")

            st, _, _ = _http(f"{model.origin}/release", method="POST", data=b"{}")
            self.assertEqual(st, 200)
            worker.join(timeout=5)
            self.assertEqual(len(response_holder), 1)
            code, body = response_holder[0]
            self.assertEqual(code, 200)
            next_call = json.loads(body)["choices"][0]["message"]["tool_calls"][0]
            self.assertEqual(next_call["id"], "verify")

            # Judge verdict returns accepted.
            st, _, judge_raw = _http(
                f"{model.origin}/v1/chat/completions",
                method="POST",
                data=self._chat_body("Investigate the entire Goal", [self._task_msg("check")]),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            verdict = json.loads(json.loads(judge_raw)["choices"][0]["message"]["content"])
            self.assertEqual(verdict["verdict"], "accepted")


class AcpFixtureAgentTests(unittest.TestCase):
    def test_fixture_agent_speaks_acp_v1_and_executes_isolation_scenario(self):
        script = ROOT / "runner" / "acp" / "fixture-agent.cjs"
        self.assertTrue(script.is_file())
        with tempfile.TemporaryDirectory() as td:
            requests = [
                {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}},
                {"jsonrpc": "2.0", "id": 2, "method": "authenticate", "params": {"methodId": "gateway"}},
                {"jsonrpc": "2.0", "id": 3, "method": "session/new", "params": {"cwd": td, "mcpServers": []}},
                {
                    "jsonrpc": "2.0",
                    "id": 4,
                    "method": "session/set_config_option",
                    "params": {"sessionId": "acp-fixture-session-1", "configId": "mode", "value": "default"},
                },
                {
                    "jsonrpc": "2.0",
                    "id": 5,
                    "method": "session/prompt",
                    "params": {
                        "sessionId": "acp-fixture-session-1",
                        "prompt": [{"type": "text", "text": "SCENARIO:ac13_oauth_isolation\nPARAM:canary=SECRET_XYZ"}],
                    },
                },
            ]
            proc = subprocess.run(
                ["node", str(script)],
                input="\n".join(json.dumps(r) for r in requests) + "\n",
                text=True,
                capture_output=True,
                check=True,
                timeout=15,
            )
            frames = [json.loads(line) for line in proc.stdout.splitlines() if line.strip()]
            by_id = {f["id"]: f for f in frames if "id" in f}
            self.assertEqual(by_id[1]["result"]["protocolVersion"], 1)
            self.assertEqual(by_id[3]["result"]["sessionId"], "acp-fixture-session-1")
            mode_opt = next(o for o in by_id[4]["result"]["configOptions"] if o["id"] == "mode")
            self.assertEqual(mode_opt["currentValue"], "default")
            self.assertEqual(by_id[5]["result"]["stopReason"], "end_turn")
            isolation = json.loads((Path(td) / "isolation.json").read_text())
            self.assertEqual(isolation["env_leak"], [])
            self.assertEqual(isolation["proc_leaks"], [])


class VerificationHelpersTests(unittest.TestCase):
    def test_code_png_generation_and_goal_template(self):
        codes = acceptance.generate_slide_codes(3)
        self.assertEqual(len(codes), 3)
        self.assertEqual(len(set(codes)), 3)
        for code in codes:
            self.assertEqual(len(code), 6)
            png = acceptance.generate_code_png(code)
            self.assertTrue(png.startswith(b"\x89PNG\r\n\x1a\n"))
            self.assertEqual(png[12:16], b"IHDR")
            width, height = struct.unpack(">II", png[16:24])
            self.assertGreater(width, 100)
            self.assertGreater(height, 50)
        goal = acceptance.render_goal_template("nonce-42", ["s1.png", "s2.png", "s3.png"])
        self.assertIn("nonce-42", goal)
        self.assertIn("目的", goal)
        self.assertIn("結果", goal)
        self.assertIn("次の一歩", goal)
        self.assertIn("s1.png", goal)

    def test_pptx_verification_checks_titles_pictures_and_forbids_text_codes(self):
        codes = ["AB23CD", "EF45GH", "JK67MN"]
        good_pptx = _minimal_pptx(["目的", "結果", "次の一歩"], include_pictures=True)
        res = acceptance.verify_pptx_slides(
            good_pptx, acceptance.EXPECTED_SLIDE_TITLES, forbidden_text_codes=codes, require_pictures=True
        )
        self.assertTrue(res["ok"], res)
        self.assertEqual(res["slide_count"], 3)

        bad_titles = _minimal_pptx(["Goal", "結果", "次の一歩"], include_pictures=True)
        self.assertFalse(acceptance.verify_pptx_slides(bad_titles)["ok"])

        no_pics = _minimal_pptx(["目的", "結果", "次の一歩"], include_pictures=False)
        self.assertFalse(acceptance.verify_pptx_slides(no_pics, require_pictures=True)["ok"])

        leaked_code = _minimal_pptx(
            ["目的", "結果", "次の一歩"], include_pictures=True, body_texts=["AB23CD", "ok", "ok"]
        )
        leaked = acceptance.verify_pptx_slides(leaked_code, forbidden_text_codes=codes, require_pictures=True)
        self.assertFalse(leaked["ok"])
        self.assertTrue(any("AB23CD" in e for e in leaked["errors"]))

    def test_pdf_and_cjk_font_verification(self):
        good_fonts = (
            "name                                 type              encoding         emb sub uni object ID\n"
            "------------------------------------ ----------------- ---------------- --- --- --- ---------\n"
            "ABCDEF+NotoSansCJKjp-Regular         CID TrueType      Identity-H       yes yes yes     12  0\n"
        )
        ok = acceptance.verify_pdf_document(
            Path("deck.pdf"),
            expected_pages=3,
            extracted_text="目的\n結果\n次の一歩\n",
            pdffonts_output=good_fonts,
            page_count=3,
        )
        self.assertTrue(ok["ok"], ok)
        self.assertEqual(len(ok["cjk_fonts"]), 1)

        tofu_fonts = (
            "name                                 type              encoding         emb sub uni object ID\n"
            "------------------------------------ ----------------- ---------------- --- --- --- ---------\n"
            "Helvetica                            Type 1            Standard         no  no  no       4  0\n"
        )
        bad = acceptance.verify_pdf_document(
            Path("deck.pdf"),
            expected_pages=3,
            extracted_text="目的\n結果\n次の一歩\n",
            pdffonts_output=tofu_fonts,
            page_count=3,
        )
        self.assertFalse(bad["ok"])
        self.assertTrue(any("CJK" in e for e in bad["errors"]))

    def test_elf_and_visual_inspection_and_tenant_support(self):
        arm64_elf = b"\x7fELF\x02\x01\x01" + b"\x00" * 9 + struct.pack("<HH", 3, 0xB7) + b"\x00" * 16
        self.assertTrue(acceptance.verify_elf_binary(arm64_elf, "aarch64")["ok"])
        self.assertFalse(acceptance.verify_elf_binary(arm64_elf, "x86_64")["ok"])
        self.assertFalse(acceptance.verify_elf_binary(b"not-elf")["ok"])

        codes = ["AB23CD", "EF45GH", "JK67MN"]
        inspection = {
            "slides": [
                {"slide": 1, "title": "目的", "code": "AB23CD"},
                {"slide": 2, "title": "結果", "code": "ef45gh"},
                {"slide": 3, "title": "次の一歩", "code": "JK67MN"},
            ]
        }
        activities = [
            {"label": "file_read", "status": "done", "payload": {"path": "slide-1.png", "as": "image"}}
        ]
        self.assertTrue(acceptance.verify_visual_inspection(inspection, codes, activities)["ok"])
        # Without image-view activity, AC8 must fail even if codes match (blocks OCR-only shortcuts).
        no_view = acceptance.verify_visual_inspection(inspection, codes, [{"label": "shell", "status": "done", "payload": {}}])
        self.assertFalse(no_view["ok"])

        tenant_shared = {
            "kind": "shared",
            "harnesses": ["claude_code", "codex"],
            "subscription_harnesses": [],
        }
        self.assertTrue(acceptance.cell_support_from_tenant(tenant_shared, "claude_code", "api_key")[0])
        self.assertFalse(acceptance.cell_support_from_tenant(tenant_shared, "claude_code", "subscription")[0])
        self.assertFalse(acceptance.cell_support_from_tenant(tenant_shared, "antigravity", "api_key")[0])

    def test_build_execution_values_from_profile_dir(self):
        with tempfile.TemporaryDirectory() as td:
            prof = Path(td)
            (prof / "runner-profile.json").write_text(json.dumps({
                "runner": {
                    "image": "docker.io/library/aidash-sandbox:local@sha256:" + "a" * 64,
                    "images": {"browser": "docker.io/library/aidash-sandbox:local@sha256:" + "a" * 64},
                }
            }))
            (prof / "helper-image.txt").write_text("docker.io/library/aidash-pod-base:local@sha256:" + "b" * 64)
            (prof / "guard-image.txt").write_text("docker.io/library/aidash-guard@sha256:" + "d" * 64)
            (prof / "acp-image.txt").write_text("docker.io/library/aidash-acp:local@sha256:" + "c" * 64)
            values = acceptance.build_execution_values(
                prof, sandbox_namespace="ns-sandbox", trusted_namespace="ns-guard"
            )
            self.assertTrue(values["runner"]["enabled"])
            self.assertTrue(values["egress"]["enabled"])
            self.assertEqual(values["pods"]["warmPoolSize"], 0)
            self.assertEqual(values["pods"]["storageClassName"], "aidash-ci-scratch")
            self.assertTrue(values["runner"]["externalAgentJobs"]["enabled"])
            self.assertEqual(values["checkpoints"]["intervalSeconds"], 10)

            import shutil
            if shutil.which("helm"):
                import cluster_acceptance
                from cluster_workload_certificates import render

                chart_values = cluster_acceptance.values(
                    "aidash-frontend:local",
                    execution=values,
                    extra=acceptance.build_scripted_extra_values("aidash-acceptance"),
                )
                manifests = render(
                    cluster_acceptance.RELEASE,
                    "aidash-ops-test",
                    "00000000-0000-0000-0000-000000000001",
                    "aidash-backend:local",
                    "aidash-postgres:local",
                    cluster_acceptance.DATABASE,
                    chart_values,
                    kube_version="1.37.0",
                )
                names = {(m["kind"], m["metadata"]["name"]) for m in manifests}
                self.assertIn(("Deployment", "ops-execution-runner"), names)
                self.assertIn(("Deployment", "ops-egress"), names)
                self.assertIn(("DaemonSet", "ops-execution-guard"), names)
                self.assertIn(("ScaledObject", "ops-aidash-worker"), names)


if __name__ == "__main__":
    unittest.main()
