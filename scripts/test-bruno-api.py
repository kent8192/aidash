#!/usr/bin/env python3
"""Run the Bruno contracts of bruno_contracts.py against a real Aidash.

The stack is the one of the acceptance tests: a new PostgreSQL, the real server and an OIDC
issuer. Before Bruno starts, a real Worker brings one Task to its met Goal, so that the reads
have something to show. Published evidence holds names, statuses and which places of an answer
were wrong, and never an address, a header, a body or a credential.
"""

import argparse
import collections
import datetime
import hashlib
import json
import pathlib
import shutil
import subprocess
import tempfile
import urllib.request
import uuid

from acceptance_stack import Stack, only, wait_for
from bruno_contracts import COLLECTION, ROOT, STREAMS, api_document, operations, render
from golden_path import REPORT, ResearchModel


def finished_task(stack, owner, model):
    """A Task that one Agent worked on until a Goal Judge accepted it. Its Worker is gone afterwards."""
    agent = stack.agent(owner, model, "Researcher", "Publish one report.")
    worker = stack.worker(model, 1)
    tasks = f"/api/workspaces/{owner.workspace}/tasks"
    task = owner.api(tasks, {"request": f"Publish {REPORT}", "initial_participants": 1, "max_concurrency": 1})
    path = f"{tasks}/{task['id']}"

    def ended():
        model.check()
        assert worker.poll() is None, worker.log.read_text()[-4000:]
        now = owner.api(path)
        assert now["status"] not in ("stopped", "failed", "waiting_for_human"), now
        return now if now["status"] == "completed" else None
    detail = wait_for(ended, label="the finished Task")
    worker.terminate()
    worker.wait(timeout=30)
    artifact = only(owner.api(path + "/artifacts"), "Artifact")
    return {
        "agent": agent["id"], "agent_version": agent["version"], "task": task["id"],
        "run": next(run["id"] for run in detail["runs"] if run["role_kind"] == "participant"),
        "activity": owner.api(path + "/timeline")["activities"][0]["id"],
        "claim": only(owner.api(path + "/claims"), "Work Claim")["id"], "artifact": artifact["id"],
    }


def first_event(stack, token, path, after=None):
    """The first Message event that a client gets from the stream at `path`, as (id, message)."""
    headers = {"Authorization": "Bearer " + token, "Accept": "text/event-stream"}
    if after:
        headers["Last-Event-ID"] = after
    with urllib.request.urlopen(urllib.request.Request(stack.backend + path, headers=headers), timeout=30) as stream:
        assert stream.headers.get_content_type() == "text/event-stream", stream.headers.get_content_type()
        fields = {}
        for line in stream:
            raw = line.decode().rstrip("\r\n")
            if not raw:
                if fields.get("event") == "message" and "data" in fields:
                    return fields["id"], json.loads(fields["data"])
                fields = {}
                continue
            if raw.startswith(":"):
                continue
            name, _, value = raw.partition(": ")
            fields[name] = value
    raise AssertionError(f"{path} ended without a message event")


def streams(stack, token, variables):
    """Hold each event stream to the list that the same person can ask for once."""
    for operation in sorted(STREAMS):
        path = operation.split(" ")[1].replace("{ws}", variables["ws"]).replace("{task_id}", variables["task"])
        asked = urllib.request.Request(stack.backend + path.removesuffix("/stream"), headers={"Authorization": "Bearer " + token})
        with urllib.request.urlopen(asked, timeout=30) as response:
            listed = json.load(response)
        assert len(listed) > 1, f"{operation}: a finished Task has more than one event"
        mark, message = first_event(stack, token, path)
        assert message == listed[0], f"{operation}: the stream begins with another event than the list"
        _, message = first_event(stack, token, path, after=mark)
        assert message == listed[1], f"{operation}: a client that comes back does not go on where it was"


def summarize(report, written):
    """What of `written` ran, and what it found. Quotes only text that this repository wrote."""
    ran = {}
    repeated = set()
    for iteration in report:
        for result in iteration.get("results", []):
            name = result.get("name") or result.get("test", {}).get("filename", "")
            if name in ran:
                repeated.add(name)
            ran[name] = result
    requests = []
    for wanted in written:
        result = ran.pop(wanted["name"], None)
        found = {check["description"]: check for check in (result or {}).get("testResults") or []}
        failed = [name for name in wanted["checks"] if found.get(name, {}).get("status") != "pass"]
        # The validator names places only, and a status is no secret.
        reasons = [found[name].get("error", "") for name in failed
                   if name in found and name.startswith(("Exact HTTP", "Documented fields"))]
        requests.append({
            "name": wanted["name"], "operation": wanted["operation"], "ran": result is not None,
            "passed": result is not None and not result.get("error") and not failed and wanted["name"] not in repeated,
            "failed_checks": failed, "reasons": reasons,
        })
    covered = collections.Counter(request["operation"] for request in requests if request["operation"] and request["passed"])
    return {"passed": all(request["passed"] for request in requests) and not ran, "unexpected": len(ran),
            "passed_by_operation": dict(sorted(covered.items())), "requests": requests}


def run_bruno(cli, variables, written):
    # The raw report has credentials in it, so it never leaves this directory.
    with tempfile.TemporaryDirectory(prefix="aidash-bruno-") as private:
        environment, report = pathlib.Path(private, "environment.json"), pathlib.Path(private, "report.json")
        environment.touch(mode=0o600)
        environment.write_text(json.dumps({"name": "Disposable stack", "variables": [
            {"name": name, "value": value, "enabled": True, "secret": name.endswith("_token")}
            for name, value in variables.items()]}))
        # The scripts are this repository's own, and only this sandbox has URLSearchParams.
        ended = subprocess.run(
            [cli, "run", "-r", "--env-file", str(environment), "--disable-cookies", "--sandbox", "developer",
             "--reporter-skip-all-headers", "--reporter-json", str(report)],
            cwd=COLLECTION, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=900)
        if not report.exists():
            raise SystemExit("Bruno wrote no report:\n" + ended.stdout.decode(errors="replace")[-3000:])
        return summarize(json.loads(report.read_text()), written)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=pathlib.Path, required=True, help="the aidash program, with manage beside it")
    parser.add_argument("--evidence-dir", type=pathlib.Path, default=ROOT / "private/bruno")
    arguments = parser.parse_args()
    binary = arguments.binary.resolve(strict=True)
    cli = shutil.which("bru") or parser.error("bru is not on PATH; run this through scripts/test-bruno-api.sh")
    # Fail before the stack starts if this is a shim without a CLI behind it.
    subprocess.run([cli, "--version"], cwd=COLLECTION, stdout=subprocess.DEVNULL, check=True, timeout=120)
    document = api_document(binary)
    written = render(document)
    with ResearchModel() as model, Stack(binary, "bruno") as stack:
        model.holding.set()  # Nobody interrupts this model.
        owner, member, stranger = (stack.person(name) for name in ("owner", "member", "stranger"))
        made = owner.api("/api/tenants", {"label": "Reading group"})
        owner.tenant, owner.workspace = made["tenant"]["id"], made["default_workspace"]["id"]
        prepared = finished_task(stack, owner, model)
        tokens = {name + "_token": person.session.desktop_token()
                  for name, person in (("owner", owner), ("member", member), ("stranger", stranger))}
        variables = {"base_url": stack.backend, "browser_origin": stack.base, "tenant": owner.tenant, "ws": owner.workspace,
                     "member": member.api("/api/session")["identity_id"], **prepared, **tokens,
                     "tomorrow": (datetime.datetime.now(datetime.UTC) + datetime.timedelta(days=1)).isoformat()}
        streams(stack, tokens["owner_token"], variables)
        result = run_bruno(cli, variables, written)
    result["source"] = {
        "head": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(),
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(), "operations": len(operations(document)),
    }
    evidence = arguments.evidence_dir / uuid.uuid4().hex[:16]
    evidence.mkdir(parents=True)
    (evidence / "report.json").write_text(json.dumps(result, indent=2) + "\n")
    passed = sum(request["passed"] for request in result["requests"])
    print(f"Bruno contracts: {passed}/{len(written)} requests passed over {len(operations(document))} operations; {evidence}")
    for request in result["requests"]:
        if not request["passed"]:
            print(f"  {request['name']} [{request['operation']}]: {request['failed_checks'] or 'did not run'} {request['reasons']}")
    if not result["passed"]:
        raise SystemExit(1)


if __name__ == "__main__":
    main()
