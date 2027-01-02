#!/usr/bin/env python3
"""One Task from the dashboard to its met Goal, through the death of its Worker.

A person starts the Task in Chromium. Three equal participants ask for the same Work Claim, and
the one that gets it publishes the Deliverable. Its Worker is then killed with SIGKILL while the
model still thinks. A new Worker has to continue the same Run from what was committed: nothing is
published or submitted twice, and only a Goal Judge's verdict completes the Task.

The model is scripted, so this says nothing about the quality of a real one. With
`--browser-suite` the same stack serves the rest of the live browser specs instead.
"""

import argparse
import json
import os
import subprocess
import threading

from acceptance_stack import ROOT, PeerModel, Stack, only, say, task_input, tool_call, tool_results, wait_for

PARTICIPANTS = 3
REPORT = "report.md"
FINDING = "Reinhardt、Loco、Axumを比較しました。"
CONTENT = f"# Rust製Webフレームワークの競合調査\n\n{FINDING}\n\n| 名前 | 種類 |\n| --- | --- |\n| Axum | ライブラリ |\n"
LEASE_SECONDS = 30


class ResearchModel(PeerModel):
    """Participants that race for one Work Claim, and a judge that reads what they submitted."""

    def __init__(self, *address):
        super().__init__(*address)
        self.joined = 0
        self.holding = threading.Event()
        self.interrupted = threading.Event()

    def participant(self, messages):
        done = tool_results(messages)
        if not done:
            with self.lock:
                self.joined += 1
                name = f"member{self.joined}"
            return tool_call(f"{name}-claim", "work_claim", {
                "resource_kind": "deliverable", "resource_key": REPORT, "input_version": "1"})
        name = next(iter(done)).split("-")[0]
        claim = done[f"{name}-claim"]
        if claim.get("status") == "waiting":
            return say("Another participant holds the report, so I leave it to them.")
        if f"{name}-publish" not in done:
            return tool_call(f"{name}-publish", "artifact_publish", {
                "name": REPORT, "content": CONTENT, "media_type": "text/markdown", "input_version": "1", "claim": claim})
        if f"{name}-submit" not in done:
            if not self.holding.is_set():
                # The Worker dies during this call. Its successor asks the same again.
                self.holding.set()
                assert self.interrupted.wait(60), "the Worker was not killed"
            published = done[f"{name}-publish"]
            return tool_call(f"{name}-submit", "candidate_submit", {
                "goal_revision": 1, "answer_text": FINDING,
                "artifact_versions": [{"artifact_id": published["id"], "version": published["version"]}]})
        return say("The report is submitted.")

    def judge(self, messages):
        done = tool_results(messages)
        if "judge-read" not in done:
            return tool_call("judge-read", "file_read", task_input(messages)["candidate"]["artifact_versions"][0])
        assert FINDING in json.dumps(done["judge-read"], ensure_ascii=False), done["judge-read"]
        return say({"verdict": "accepted", "reason": "The report compares the frameworks that the Goal asks for."})


class BusyModel(PeerModel):
    """Participants that keep reading the Board, so that a person finds them at work."""

    def __init__(self):
        super().__init__()
        self.ended = threading.Event()

    def __exit__(self, *arguments):
        self.ended.set()
        super().__exit__(*arguments)

    def participant(self, messages):
        self.ended.wait(1)
        return tool_call(f"read-{len(tool_results(messages))}", "message_read", {"view": "board"})


def browser_environment(base, person):
    return {**os.environ, "AIDASH_E2E_URL": base, "AIDASH_E2E_TOKEN": person.session.desktop_token(),
            "AIDASH_E2E_WORKSPACE": person.workspace}


def start_in_dashboard(base, person):
    """Start the golden path's Task in Chromium, and return it as the server answered."""
    started = subprocess.run(["node", "web/scripts/start-goal.mjs"], cwd=ROOT, env=browser_environment(base, person),
                             stdout=subprocess.PIPE, text=True, check=True, timeout=180)
    return json.loads(started.stdout)


def browser_specs(stack, person, *selection):
    subprocess.run(["npx", "playwright", "test", "--config", "playwright.config.ts", *selection], cwd=ROOT / "web",
                   env=browser_environment(stack.base, person), check=True, timeout=1800)


def published(person, path):
    """The Run that published the report and still works on it, with the version that it published."""
    task = person.api(path)
    report = only(person.api(f"{path}/artifacts"), "Artifact version before the crash")
    author = next(run for run in task["runs"] if run["id"] == report["author_run_id"])
    assert author["phase"] == "running" and len(task["runs"]) == PARTICIPANTS, task["runs"]
    return author, report


def completed(person, path):
    """The Task once its Goal is met, else None. Any other end fails the test."""
    task = person.api(path)
    assert task["status"] not in ("stopped", "failed", "waiting_for_human"), task
    return task if task["status"] == "completed" else None


def check_recovery(person, path, author, report, task):
    """The same Run went on after its Worker's death, and nothing was published or submitted twice."""
    recovered = next(run for run in task["runs"] if run["id"] == author["id"])
    assert recovered["execution_generation"] > author["execution_generation"], recovered
    roles = [run["role_kind"] for run in task["runs"]]
    assert roles.count("participant") == PARTICIPANTS and roles.count("goal_judge") == 1, roles
    assert only(person.api(f"{path}/artifacts"), "Artifact version") == report
    claim = only(person.api(f"{path}/claims"), "Work Claim")
    assert claim["holder_run_id"] == author["id"], claim
    candidate = only(person.api(f"{path}/candidates"), "submission")
    assert candidate["submitter_run_id"] == author["id"] and candidate["status"] == "accepted", candidate
    assert task["deliverable_candidate_id"] == candidate["id"], task
    judgment = only(person.api(f"{path}/judgments"), "judgment")
    assert judgment["verdict"]["verdict"] == "accepted", judgment
    return recovered


def delivered(person, path):
    return [message for message in person.api(f"{path}/messages")
            if message["author_kind"] == "system" and message["body"] == FINDING]


def golden_path(binary):
    with ResearchModel() as model, Stack(binary, "golden", dashboard=True) as stack:
        ann = stack.person("ann")
        stack.agent(ann, model, "Researcher", "Compare what the Goal asks for and publish one report.")
        first = stack.worker(model, PARTICIPANTS)
        task = start_in_dashboard(stack.base, ann)
        path = f"/api/workspaces/{ann.workspace}/tasks/{task['id']}"

        def held():
            model.check()
            assert first.poll() is None, first.log.read_text()[-4000:]
            return model.holding.is_set()
        wait_for(held, label="the published report")
        author, report = published(ann, path)
        first.kill()
        first.wait(timeout=10)
        model.interrupted.set()

        second = stack.worker(model, PARTICIPANTS)

        def ended():
            model.check()
            assert second.poll() is None, second.log.read_text()[-4000:]
            return completed(ann, path)
        after = wait_for(ended, timeout=LEASE_SECONDS + 120, label="the met Goal")

        recovered = check_recovery(ann, path, author, report, after)
        only(wait_for(lambda: delivered(ann, path), label="the delivered answer"), "delivered answer")
        browser_specs(stack, ann, "--grep", "@golden-path")
        model.check()
        only(delivered(ann, path), "delivered answer")
        print(f"Golden path passed: Task {task['id']} met its Goal after SIGKILL of Worker {first.pid}. Run {author['id']} "
              f"went from generation {author['execution_generation']} to {recovered['execution_generation']}.", flush=True)


def browser_suite(binary):
    with BusyModel() as model, Stack(binary, "browser", dashboard=True) as stack:
        ann = stack.person("ann")
        stack.agent(ann, model, "Researcher", "Work on the Goal.")
        worker = stack.worker(model, PARTICIPANTS)
        browser_specs(stack, ann, "--grep-invert", "@golden-path")
        model.check()
        assert worker.poll() is None and model.requests, worker.log.read_text()[-4000:]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", required=True, help="the aidash program, with manage beside it")
    parser.add_argument("--browser-suite", action="store_true", help="run the live browser specs that are not @golden-path")
    arguments = parser.parse_args()
    (browser_suite if arguments.browser_suite else golden_path)(arguments.binary)


if __name__ == "__main__":
    main()
