#!/usr/bin/env python3
"""Open an app in a real App Pod of the disposable capability-test cluster (#1658 d50).

Speaks to the Runner as the server does, and to the Pod from a Pod with the
Preview gateway's labels, under the NetworkPolicy the chart renders.
"""
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import time
import urllib.request

from workload_fixture import client

ROOT = Path(__file__).resolve().parent.parent
SANDBOX, GATEWAYS = "aidash-sandbox", "aidash-ci-egress"
PIN = "@sha256:" + "a" * 64
SERVER = """
const asks = async (url: string) => {
  try { return String((await fetch(url, { signal: AbortSignal.timeout(5000) })).status); }
  catch { return "refused"; }
};
export default {
  async fetch(request: Request): Promise<Response> {
    const token = request.headers.get("x-aidash-viewer-token") ?? "";
    const app_api = await fetch("http://api.aidash.internal/app-pod-check", {
      headers: { authorization: `Bearer ${token}` },
    }).then((answer) => String(answer.status), (error) => String(error));
    let disk = "read-only";
    try { await Deno.writeTextFile("/app/pkg/files/x", "x"); disk = "written"; } catch { /* expected */ }
    return Response.json({ app_api, outside: await asks("http://1.1.1.1/"), disk });
  },
};
"""
TOOL = """import json, sys
import socket
question = json.load(sys.stdin)
try:
    socket.create_connection(("1.1.1.1", 80), 5).close()
    outside = "reached"
except OSError:
    outside = "refused"
print(json.dumps({"twice": question["number"] * 2, "outside": outside}))
"""


def package(version):
    schema = {"type": "object"}
    manifest = {"id": "acme.check", "version": version, "name": "Check", "entry": "server.ts",
                "declared_effects": [], "bundled_tools": [
                    {"name": "double", "runtime": "python", "entry": "tools/double.py", "declared_effects": [],
                     "input_schema": schema, "output_schema": schema}]}
    return packed({"app.json": json.dumps(manifest).encode(), "server.ts": SERVER.encode(),
                   "tools/double.py": TOOL.encode()})


def shipped(app):
    """The package of a built-in app, without its tests."""
    root = ROOT / "apps/builtin" / app
    names = [path.relative_to(root) for path in sorted(root.rglob("*")) if path.is_file()]
    return packed({str(name): (root / name).read_bytes() for name in names
                   if not {"testing", "__pycache__"} & set(name.parts) and "test" not in name.stem.split("_")})


def packed(files):
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w") as archive:
        for name, content in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(content)
            archive.addfile(info, io.BytesIO(content))
    return out.getvalue()


def app_pod_policy():
    """The App Pods' NetworkPolicy, as the chart renders it."""
    values = {"deployment": {"id": "aidash://local"}, "existingSecret": "runtime",
              "capabilities": {"storage": {"type": "gcs", "bucket": "capabilities"}},
              "preview": {"enabled": True, "inProcess": False, "domain": "localhost"},
              "execution": {"sandboxNamespace": SANDBOX, "sandboxImage": "sandbox" + PIN,
                            "guard": {"enabled": True, "image": "guard" + PIN},
                            "runner": {"enabled": True, "image": "runner" + PIN, "appPods": {"image": "apps" + PIN}},
                            "pods": {"enabled": True, "helperImage": "helper" + PIN, "storageClassName": "scratch"},
                            "egress": {"enabled": True, "clusterIP": "10.96.0.90", "port": 8080}}}
    rendered = subprocess.run(
        ["helm", "template", "aidash", ROOT / "deploy/helm/aidash", "--namespace", GATEWAYS,
         "--show-only", "templates/preview.yaml", "--kube-version", "1.37.0", "-f", "-"],
        input=json.dumps(values), capture_output=True, text=True, check=True).stdout
    documents = [part for part in rendered.split("\n---\n") if "name: aidash-app-pods\n" in part]
    assert len(documents) == 1, rendered
    return documents[0]


class Cluster:
    def __init__(self, directory):
        profile = json.loads((directory / "profile.json").read_text())["runner"]
        self.endpoint, self.image = profile["endpoint"], profile["image"]
        self.runner = client(directory / "server")
        self.environment = dict(os.environ, KUBECONFIG=str(directory / "kubeconfig"))

    def kubectl(self, *args, data=None, check=True):
        return subprocess.run(["kubectl", *args], input=data, env=self.environment, check=check,
                              capture_output=True, text=True, timeout=180)

    def post(self, path, body):
        raw = isinstance(body, bytes)
        request = urllib.request.Request(
            self.endpoint + path, data=body if raw else json.dumps(body).encode(),
            headers={"content-type": "application/octet-stream" if raw else "application/json"})
        with self.runner.open(request, timeout=120) as response:
            return json.load(response)

    def opened(self, key, archive):
        """The address of the ready Pod, and how long that took."""
        started, waits = time.monotonic(), None
        while time.monotonic() - started < 120:
            state = self.post("/v3/app-pods/ensure", key)
            if state["state"] == "ready":
                return state["address"], time.monotonic() - started
            if state["state"] == "needs_package" and state["pod"] != waits:
                waits = state["pod"]
                self.post(f"/v3/app-pods/{waits}/package", archive)
            elif state["state"] in ("failed", "no_room"):
                raise SystemExit(f"the app did not open: {state}")
            time.sleep(0.25)
        raise SystemExit("the app did not open within 120 seconds")

    def fetch(self, pod, address, path="/"):
        """What a Pod of the application namespace gets from the App Pod."""
        program = ("import sys, urllib.request as u, urllib.error as e\n"
                   "r = u.Request('http://' + sys.argv[1], headers={'x-aidash-viewer-token': 'aidash_app_check'})\n"
                   "try: print(u.urlopen(r, timeout=20).read().decode())\n"
                   "except e.HTTPError as answer: print(answer.read().decode())")
        done = self.kubectl("-n", GATEWAYS, "exec", pod, "--", "python3", "-I", "-c", program, address + path, check=False)
        return done.stdout.strip() if done.returncode == 0 else None


def withdraw_within_minute(cluster, named, pods):
    before = pods()
    assert len(before) == 1, before
    asked = time.monotonic()
    reply = cluster.post("/v3/app-pods/stop", named)
    ending = reply["ending"]
    assert type(ending) is int and 0 <= ending <= len(before), reply
    remaining = pods()
    # Zero means the Runner confirmed deletion within its reply budget, not
    # that it asked to stop no Pods. A pending deletion may finish later.
    assert ending != 0 or not remaining, (reply, remaining)
    while remaining:
        assert time.monotonic() - asked < 60, (reply, remaining)
        time.sleep(1)
        remaining = pods()
    elapsed = time.monotonic() - asked
    assert elapsed < 60, (reply, elapsed)
    return elapsed


def main():
    cluster = Cluster(Path(sys.argv[1]).resolve())
    cluster.kubectl("apply", "-f", "-", data=app_pod_policy())
    for name, component in (("preview", "preview"), ("stranger", "frontend")):
        cluster.kubectl("-n", GATEWAYS, "run", name, "--image=" + cluster.image, "--image-pull-policy=Never",
                        f"--labels=app.kubernetes.io/instance=aidash,app.kubernetes.io/component={component}",
                        "--command", "--", "sleep", "infinity")
    cluster.kubectl("-n", GATEWAYS, "wait", "--for=condition=Ready", "pod/preview", "pod/stranger", "--timeout=120s")
    archive = package("1.0.0")
    key = {"tenant": "acme", "app": "acme.check", "version": "1.0.0", "package": hashlib.sha256(archive).hexdigest()}

    address, cold = cluster.opened(key, archive)
    # The stub Egress gateway knows no such path, so its 404 shows that the request arrived.
    expected = {"app_api": "404", "outside": "refused", "disk": "read-only"}
    page = json.loads(cluster.fetch("preview", address) or "null")
    assert page == expected, page
    log = cluster.kubectl("-n", GATEWAYS, "logs", "pod/gateway").stdout
    log += cluster.kubectl("-n", GATEWAYS, "logs", "pod/gateway", "--tail=50").stderr
    assert "http://api.aidash.internal/app-pod-check" in log, log[-2000:]
    assert cluster.fetch("stranger", address) is None, "another Pod reached the app"

    reply = cluster.post("/v3/app-pods/tools/call", dict(
        key, tool="double", input={"number": 21}, token="aidash_app_check", seconds=30))
    assert reply == {"outcome": "succeeded", "output": {"twice": 42, "outside": "refused"}}, reply

    def pods():
        return cluster.kubectl("-n", SANDBOX, "get", "pods", "-l", "aidash-app-pod=true", "-o", "name").stdout.split()
    (name,) = pods()
    cluster.kubectl("-n", SANDBOX, "delete", name, "--wait=true", "--timeout=90s")
    address, again = cluster.opened(key, archive)
    assert json.loads(cluster.fetch("preview", address) or "null") == expected, "the app did not come back"

    # A withdrawn version is gone within a minute (#1658 d13).
    named = {field: key[field] for field in ("tenant", "app", "version")}
    ended = withdraw_within_minute(cluster, named, pods)

    # The shipped Reports app starts too. The stub Egress gateway (python3 -m http.server)
    # answers POST /api/app with 501, which Reports surfaces in an alert (#1868).
    archive = shipped("reports")
    key = {"tenant": "acme", "app": "aidash.reports", "version": "1.0.0", "package": hashlib.sha256(archive).hexdigest()}
    address, reports = cluster.opened(key, archive)
    page = cluster.fetch("preview", address)
    assert page and 'id="app-content"' in page, page
    page = cluster.fetch("preview", address, "/view")
    assert page and 'class="rp-alert"' in page and "501" in page, page
    reply = cluster.post("/v3/app-pods/tools/call", dict(
        key, tool="report-clock", input={}, token="aidash_app_check", seconds=30))
    assert reply == {"outcome": "succeeded", "output": [{"kind": "daily_pace_check"}]}, reply
    cluster.kubectl("-n", GATEWAYS, "delete", "pod", "preview", "stranger", "--wait=false")
    print(json.dumps({"cold_seconds": round(cold, 1), "reopened_seconds": round(again, 1), "reports_seconds": round(reports, 1),
                      "ended_seconds": round(ended, 1)}))


if __name__ == "__main__":
    main()
