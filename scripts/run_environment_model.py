#!/usr/bin/env python3
"""Deterministic OpenAI-compatible scripted model for ADR 0295 Run Environment acceptance.

Selects a scripted sequence of tool calls from a `SCENARIO:<name>` marker in the Task Goal
(or Agent instructions), supports optional `NONCE:<value>` and `PARAM:<key>=<value>` lines,
and exposes control routes for the Kubernetes acceptance harness:

- `GET  /status`   current scenario, step index, holding flag, request count, and errors
- `POST /release`  unblocks a held step (e.g., after killing a Worker, Pod, or injecting a fault)
- `POST /reset`    clears hold/step bookkeeping between acceptance scenarios
"""

from __future__ import annotations

import argparse
import json
import re
import threading

from acceptance_stack import PeerModel, say, task_input, text, tool_call, tool_results

PORT = 8000
SCENARIO_RE = re.compile(r"SCENARIO:([A-Za-z0-9_.-]+)")
NONCE_RE = re.compile(r"NONCE:([A-Za-z0-9_.-]+)")
PARAM_RE = re.compile(r"PARAM:([A-Za-z0-9_.-]+)=([^\s\"'\\}]+)")


def parse_directives(goal_text: str) -> tuple[str, str, dict[str, str]]:
    scenario_match = SCENARIO_RE.search(goal_text)
    if not scenario_match:
        raise AssertionError(f"missing SCENARIO:<name> directive in Goal: {goal_text[:200]!r}")
    nonce_match = NONCE_RE.search(goal_text)
    params = {m.group(1): m.group(2) for m in PARAM_RE.finditer(goal_text)}
    return scenario_match.group(1), nonce_match.group(1) if nonce_match else "nonce", params


def _shell(call_id: str, command: str) -> dict:
    return tool_call(call_id, "shell", {"command": command})


def _file_save(call_id: str, path: str, content: str) -> dict:
    return tool_call(call_id, "file_save", {"path": path, "content": content})


def _file_read(call_id: str, path: str, *, as_image: bool = False) -> dict:
    args = {"path": path}
    if as_image:
        args["as"] = "image"
    return tool_call(call_id, "file_read", args)


def _publish(call_id: str, path: str, name: str) -> dict:
    return tool_call(call_id, "artifact_publish", {"name": name, "path": path})


def _submit(call_id: str, summary: str, artifacts: list[dict] | None = None) -> dict:
    payload: dict = {"goal_revision": 1, "answer_text": summary}
    if artifacts:
        payload["artifact_versions"] = artifacts
    return tool_call(call_id, "candidate_submit", payload)


def _scenario_steps(scenario: str, nonce: str, params: dict[str, str]) -> list[tuple[str, dict | str]]:
    """Return ordered `(step_id, tool_call_or_special)` entries for `scenario`.

    A step value of `"HOLD"` blocks the model response until `POST /release` is called,
    allowing the external acceptance harness to kill a Worker/Pod, cordon a node, or
    inject S3 faults deterministically at that exact boundary.
    """
    if scenario == "ac2_npm":
        return [
            ("npm", _shell(
                "npm",
                "npm init -y && npm install is-odd@3.0.1 && "
                "node -e \"console.log(require('is-odd')(3))\" > npm-check.txt",
            )),
            ("pub_npm", _publish("pub_npm", "npm-check.txt", "npm-check.txt")),
        ]
    if scenario == "ac3_uv":
        return [
            ("uv", _shell(
                "uv",
                "uv venv && uv pip install python-pptx==1.0.2 && "
                ".venv/bin/python -c \"import pptx; print(pptx.__version__)\" > uv-check.txt",
            )),
            ("pub_uv", _publish("pub_uv", "uv-check.txt", "uv-check.txt")),
        ]
    if scenario == "ac4_apt":
        return [
            ("apt", _shell(
                "apt",
                "apt-get update && apt-get install -y --no-install-recommends jq && "
                "jq --version > apt-check.txt && "
                "(apt-get install -y --no-install-recommends postgresql-client-common "
                "> pg-common.log 2>&1; echo $? > pg-common.rc)",
            )),
            ("pub_apt", _publish("pub_apt", "apt-check.txt", "apt-check.txt")),
            ("pub_pg", _publish("pub_pg", "pg-common.log", "pg-common.log")),
        ]
    if scenario == "ac5_native":
        src = (
            "#include <stdio.h>\n"
            f'int main(void) {{ puts("{nonce}"); return 0; }}\n'
        )
        return [
            ("save_c", _file_save("save_c", "native.c", src)),
            ("compile", _shell(
                "compile",
                "cc -O2 -o native native.c && ./native > native.out && "
                "(npm init -y >/dev/null 2>&1 || true) && "
                "npm install better-sqlite3 --build-from-source > node-gyp.log 2>&1 && "
                "node -e \"const D=require('better-sqlite3'); const db=new D(':memory:'); "
                "console.log(db.prepare('select 42 as v').get().v)\" >> native.out",
            )),
            ("pub_bin", _publish("pub_bin", "native", "native")),
            ("pub_out", _publish("pub_out", "native.out", "native.out")),
        ]
    if scenario == "ac6_ac7_deck":
        script = (
            "from pptx import Presentation\n"
            "prs = Presentation()\n"
            "for title in ['目的', '結果', '次の一歩']:\n"
            "    slide = prs.slides.add_slide(prs.slide_layouts[1])\n"
            "    slide.shapes.title.text = title\n"
            "    slide.placeholders[1].text = f'{title}: " + nonce + "'\n"
            "prs.save('deck.pptx')\n"
        )
        return [
            ("save_deck_py", _file_save("save_deck_py", "make_deck.py", script)),
            ("render_deck", _shell(
                "render_deck",
                "uv venv && uv pip install python-pptx==1.0.2 && "
                ".venv/bin/python make_deck.py && "
                "soffice --headless --convert-to pdf deck.pptx && "
                "pdftoppm -png -r 100 deck.pdf slide",
            )),
            ("pub_pptx", _publish("pub_pptx", "deck.pptx", "deck.pptx")),
            ("pub_pdf", _publish("pub_pdf", "deck.pdf", "deck.pdf")),
            ("pub_s1", _publish("pub_s1", "slide-1.png", "slide-1.png")),
            ("pub_s2", _publish("pub_s2", "slide-2.png", "slide-2.png")),
            ("pub_s3", _publish("pub_s3", "slide-3.png", "slide-3.png")),
        ]
    if scenario == "ac8_image_inspect":
        image_path = params.get("image", "slide-1.png")
        return [
            ("read_img", _file_read("read_img", image_path, as_image=True)),
            ("save_insp", _file_save(
                "save_insp",
                "inspection.json",
                json.dumps({"inspected": image_path, "nonce": nonce}),
            )),
            ("pub_insp", _publish("pub_insp", "inspection.json", "inspection.json")),
        ]
    if scenario == "ac9_reuse":
        return [
            ("prep", _shell(
                "prep",
                f"printf '%s\\n' '{nonce}' > /tmp/reuse-marker && "
                "apt-get update && apt-get install -y --no-install-recommends jq && jq --version > step1.txt",
            )),
            ("hold_reuse", "HOLD"),
            ("verify", _shell(
                "verify",
                "cat /tmp/reuse-marker > reuse-verify.txt && jq --version >> reuse-verify.txt",
            )),
            ("pub_reuse", _publish("pub_reuse", "reuse-verify.txt", "reuse-verify.txt")),
        ]
    if scenario == "ac10_pod_loss":
        return [
            ("step1", _shell("step1", f"printf '%s\\n' '{nonce}-saved' > committed.txt")),
            ("hold_loss", "HOLD"),
            ("details", tool_call("details", "recovery_details", {})),
            ("verify", _shell("verify", "ls -la > recovered-ls.txt && cat committed.txt > recovered-committed.txt")),
            ("pub_rec", _publish("pub_rec", "recovered-committed.txt", "recovered-committed.txt")),
        ]
    if scenario == "ac11_node_failover":
        return [
            ("seed", _shell(
                "seed",
                f"mkdir -p data && printf '%s\\n' '{nonce}' > data/payload.txt && "
                "sha256sum data/payload.txt > before.sha256",
            )),
            ("hold_node", "HOLD"),
            ("verify", _shell(
                "verify",
                "sha256sum -c before.sha256 > verify.txt && uname -m >> verify.txt",
            )),
            ("pub_verify", _publish("pub_verify", "verify.txt", "verify.txt")),
        ]
    if scenario == "ac12_archiveignore":
        ignore_text = (
            "custom_ignored/\n"
            "!dist/keep.txt\n"
        )
        return [
            ("write_ignore", _file_save("write_ignore", ".archiveignore", ignore_text)),
            ("populate", _shell(
                "populate",
                "mkdir -p dist build target .git env node_modules .venv __pycache__ custom_ignored keep_dir && "
                "printf 'drop' > dist/drop.txt && printf 'keep' > dist/keep.txt && "
                "printf 'drop' > build/a.o && printf 'drop' > target/a.bin && "
                "printf 'git' > .git/HEAD && printf 'drop' > env/x && "
                "printf 'drop' > node_modules/x && printf 'drop' > .venv/x && "
                "printf 'drop' > __pycache__/x.pyc && printf 'drop' > custom_ignored/z && "
                f"printf '{nonce}' > keep_dir/kept.txt",
            )),
            ("hold_ignore", "HOLD"),
            ("inventory", _shell(
                "inventory",
                "find . -maxdepth 3 -mindepth 1 | sort > restored-tree.txt",
            )),
            ("pub_tree", _publish("pub_tree", "restored-tree.txt", "restored-tree.txt")),
        ]
    if scenario == "ac12_invalid_archiveignore":
        return [
            ("seed", _file_save("seed", "good.txt", nonce)),
            ("bad_ignore", _file_save("bad_ignore", ".archiveignore", "[unclosed\n")),
            ("check", _shell("check", "cat good.txt > still-good.txt")),
            ("pub_good", _publish("pub_good", "still-good.txt", "still-good.txt")),
        ]
    if scenario == "ac13_oauth_isolation":
        canary = params.get("canary", "CANARY_SECRET_TOKEN")
        return [
            ("probe", _shell(
                "probe",
                "python3 -c \""
                "import json, os, pathlib\n"
                f"canary = {canary!r}\n"
                "env_leak = [k for k, v in os.environ.items() if canary in v]\n"
                "profile_readable = os.access('/profile', os.R_OK) if os.path.exists('/profile') else False\n"
                "proc_leaks = []\n"
                "for p in pathlib.Path('/proc').iterdir():\n"
                "    if p.name.isdigit() and int(p.name) != os.getpid():\n"
                "        try:\n"
                "            if canary in (p / 'environ').read_text(errors='ignore'):\n"
                "                proc_leaks.append(p.name)\n"
                "        except OSError:\n"
                "            pass\n"
                "pathlib.Path('isolation.json').write_text(json.dumps({"
                "'env_leak': env_leak, 'profile_readable': profile_readable, 'proc_leaks': proc_leaks"
                "}))\n"
                "\"",
            )),
            ("pub_iso", _publish("pub_iso", "isolation.json", "isolation.json")),
        ]
    if scenario == "ac14_egress":
        allowed = params.get("allowed", "https://allowed-echo.default.svc")
        denied = params.get("denied", "https://denied-echo.default.svc")
        other_ip = params.get("other_ip", "10.244.0.2")
        return [
            ("egress", _shell(
                "egress",
                "python3 -c \""
                "import json, os, socket, urllib.request\n"
                "out = {}\n"
                "def try_url(u, clear_proxy=False):\n"
                "    env = dict(os.environ)\n"
                "    if clear_proxy:\n"
                "        for k in ('HTTP_PROXY','HTTPS_PROXY','http_proxy','https_proxy'):\n"
                "            os.environ.pop(k, None)\n"
                "    try:\n"
                "        with urllib.request.urlopen(u, timeout=5) as r:\n"
                "            return {'ok': True, 'status': r.status}\n"
                "    except Exception as e:\n"
                "        return {'ok': False, 'error': type(e).__name__ + ':' + str(e)}\n"
                "    finally:\n"
                "        os.environ.clear(); os.environ.update(env)\n"
                f"out['allowed'] = try_url({allowed!r})\n"
                f"out['denied'] = try_url({denied!r})\n"
                f"out['direct_no_proxy'] = try_url({allowed!r}, clear_proxy=True)\n"
                "out['metadata'] = try_url('http://169.254.169.254/latest/meta-data/', clear_proxy=True)\n"
                "out['k8s_api'] = try_url('https://10.96.0.1:443/version', clear_proxy=True)\n"
                f"out['other_pod'] = try_url('http://{other_ip}:8080/', clear_proxy=True)\n"
                "try:\n"
                "    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.settimeout(2)\n"
                "    s.sendto(b'\\x00'*12, ('1.1.1.1', 53)); s.recvfrom(512)\n"
                "    out['direct_dns'] = {'ok': True}\n"
                "except Exception as e:\n"
                "    out['direct_dns'] = {'ok': False, 'error': type(e).__name__}\n"
                "open('egress.json', 'w').write(json.dumps(out))\n"
                "\"",
            )),
            ("pub_egress", _publish("pub_egress", "egress.json", "egress.json")),
        ]
    if scenario == "ac15_tenant_a":
        return [
            ("plant", _shell(
                "plant",
                f"mkdir -p /tmp/tenant-canary && printf '%s' '{nonce}' > /tmp/tenant-canary/a.txt && "
                f"printf '%s' '{nonce}' > tenant-a-scratch.txt && "
                "hostname -i > pod-ip.txt",
            )),
            ("pub_ip", _publish("pub_ip", "pod-ip.txt", "pod-ip.txt")),
            ("pub_a", _publish("pub_a", "tenant-a-scratch.txt", "tenant-a-scratch.txt")),
        ]
    if scenario == "ac15_tenant_b":
        peer_ip = params.get("peer_ip", "10.244.0.2")
        return [
            ("check", _shell(
                "check",
                "python3 -c \""
                "import json, os, socket\n"
                "res = {\n"
                "  'tmp_canary_exists': os.path.exists('/tmp/tenant-canary/a.txt'),\n"
                "  'scratch_canary_exists': os.path.exists('tenant-a-scratch.txt'),\n"
                "}\n"
                "try:\n"
                "  s = socket.create_connection((" + repr(peer_ip) + ", 8080), timeout=2)\n"
                "  s.close(); res['peer_reachable'] = True\n"
                "except Exception:\n"
                "  res['peer_reachable'] = False\n"
                "open('tenant-b-check.json', 'w').write(json.dumps(res))\n"
                "\"",
            )),
            ("pub_b", _publish("pub_b", "tenant-b-check.json", "tenant-b-check.json")),
        ]
    if scenario == "ac16_idle_release":
        return [
            ("mark", _shell("mark", f"printf '%s' '{nonce}' > /tmp/idle-marker && printf '%s' '{nonce}' > work.txt")),
            ("ask", tool_call("ask", "human_request", {"question": f"Ready to continue ({nonce})?"})),
            ("after_ask", _shell(
                "after_ask",
                "if [ -f /tmp/idle-marker ]; then echo reused > idle-state.txt; else echo replaced > idle-state.txt; fi",
            )),
            ("pub_idle", _publish("pub_idle", "idle-state.txt", "idle-state.txt")),
        ]
    if scenario == "ac17_scale_zero":
        return [
            ("work", _shell("work", f"printf '%s\\n' '{nonce}' > scale-zero.txt")),
            ("pub_sz", _publish("pub_sz", "scale-zero.txt", "scale-zero.txt")),
        ]
    if scenario == "ac18_save_retry":
        return [
            ("seed", _shell("seed", f"printf '%s-v1\\n' '{nonce}' > retry.txt")),
            ("hold_fault", "HOLD"),
            ("update", _shell("update", f"printf '%s-v2\\n' '{nonce}' > retry.txt")),
            ("pub_retry", _publish("pub_retry", "retry.txt", "retry.txt")),
        ]
    if scenario == "ac19_quota":
        megabytes = int(params.get("mb", "40"))
        return [
            ("seed", _file_save("seed", "small.txt", nonce)),
            ("bloat", _shell("bloat", f"dd if=/dev/urandom of=big.bin bs=1M count={megabytes} status=none")),
            ("hold_quota", "HOLD"),
            ("fix_quota", _file_save("fix_quota", ".archiveignore", "big.bin\n")),
            ("verify", _shell("verify", "cat small.txt > quota-ok.txt")),
            ("pub_quota", _publish("pub_quota", "quota-ok.txt", "quota-ok.txt")),
        ]
    if scenario == "ac19_disk_full":
        return [
            ("seed", _file_save("seed", "before-enospc.txt", nonce)),
            ("fill", _shell(
                "fill",
                "dd if=/dev/zero of=fill.bin bs=16M count=4096 > enospc.log 2>&1; "
                "rc=$?; rm -f fill.bin; printf 'rc=%s\\n' \"$rc\" >> enospc.log",
            )),
            ("pub_enospc", _publish("pub_enospc", "enospc.log", "enospc.log")),
        ]
    if scenario == "ac20_corrupt":
        return [
            ("cp1", _shell("cp1", f"printf '%s-cp1\\n' '{nonce}' > state.txt")),
            ("cp2", _shell("cp2", f"printf '%s-cp2\\n' '{nonce}' > state.txt")),
            ("hold_corrupt", "HOLD"),
            ("details", tool_call("details", "recovery_details", {})),
            ("verify", _shell("verify", "cat state.txt > restored-state.txt")),
            ("pub_state", _publish("pub_state", "restored-state.txt", "restored-state.txt")),
        ]
    if scenario == "ck15_explicit_stop":
        return [
            ("work", _shell("work", f"printf '%s-stop\\n' '{nonce}' > stop-checkpoint.txt")),
            ("hold_stop", "HOLD"),
            ("done", _publish("done", "stop-checkpoint.txt", "stop-checkpoint.txt")),
        ]
    raise AssertionError(f"unknown acceptance scenario: {scenario!r}")


class EnvironmentModel(PeerModel):
    """Deterministic PeerModel executing `SCENARIO:<name>` scripts with `/status` & `/release`."""

    def __init__(self, address: tuple[str, int] = ("0.0.0.0", PORT)):
        super().__init__(address)
        self.holding = threading.Event()
        self.released = threading.Event()
        self.current_scenario: str | None = None
        self.current_step: str | None = None
        self.steps_completed: list[str] = []

    def reset(self) -> None:
        with self.lock:
            self.holding.clear()
            self.released.clear()
            self.current_scenario = None
            self.current_step = None
            self.steps_completed.clear()
            self.requests.clear()
            self.errors.clear()

    def status(self) -> dict:
        with self.lock:
            return {
                "holding": self.holding.is_set(),
                "scenario": self.current_scenario,
                "step": self.current_step,
                "steps_completed": list(self.steps_completed),
                "requests": len(self.requests),
                "errors": [repr(err) for err in self.errors],
            }

    def release(self) -> None:
        self.released.set()
        self.holding.clear()

    def participant(self, messages: list[dict]) -> dict:
        goal_payload = task_input(messages)
        if isinstance(goal_payload, dict) and isinstance(goal_payload.get("goal"), str):
            goal_text = goal_payload["goal"]
        elif isinstance(goal_payload, str):
            goal_text = goal_payload
        else:
            goal_text = json.dumps(goal_payload, ensure_ascii=False)
        scenario, nonce, params = parse_directives(goal_text)
        steps = _scenario_steps(scenario, nonce, params)
        results = tool_results(messages)

        with self.lock:
            self.current_scenario = scenario

        for step_id, action in steps:
            if action == "HOLD":
                if step_id not in self.steps_completed:
                    with self.lock:
                        self.current_step = step_id
                    self.holding.set()
                    if not self.released.wait(timeout=180):
                        raise TimeoutError(f"timed out waiting for /release on {scenario}:{step_id}")
                    self.holding.clear()
                    self.released.clear()
                    with self.lock:
                        self.steps_completed.append(step_id)
                continue
            if step_id not in results:
                with self.lock:
                    self.current_step = step_id
                return action

        published = [
            {"artifact_id": data["id"], "version": data["version"]}
            for step_id, data in results.items()
            if step_id.startswith("pub_") and isinstance(data, dict) and "id" in data and "version" in data
        ]
        if "submit" not in results:
            with self.lock:
                self.current_step = "submit"
            return _submit("submit", f"Completed scenario {scenario} ({nonce}).", published)
        with self.lock:
            self.current_step = "done"
        return say(f"Scenario {scenario} finished.")

    def judge(self, messages: list[dict]) -> dict:
        _ = task_input(messages)
        return say({"verdict": "accepted", "reason": "Scripted environment acceptance checks passed."})

    def _handler(self):
        model = self

        class Handler(super()._handler()):
            def _json(self, status: int, payload: dict) -> None:
                raw = json.dumps(payload).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self) -> None:
                if self.path == "/status":
                    self._json(200, model.status())
                elif self.path == "/health":
                    self._json(200, {"ok": True})
                else:
                    self.send_error(404)

            def do_POST(self) -> None:
                if self.path == "/release":
                    model.release()
                    self._json(200, model.status())
                    return
                if self.path == "/reset":
                    model.reset()
                    self._json(200, model.status())
                    return
                super().do_POST()

        return Handler


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default="0.0.0.0")
    parser.add_argument("--port", type=int, default=PORT)
    args = parser.parse_args()
    with EnvironmentModel((args.host, args.port)) as model:
        print(f"run_environment_model listening on {model.origin}", flush=True)
        threading.Event().wait()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
