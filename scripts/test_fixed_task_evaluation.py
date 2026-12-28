"""Tests for the fixed-task evaluator (#122): corpus, oracles, scoring, fixture, guard rails.

These run without Docker, credentials or network: every Node interaction goes
through an in-memory fake of the HTTP API.
"""
import argparse
import contextlib
import datetime
import http.server
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import tomllib
import unittest
from unittest import mock
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parent))
import fixed_task_evaluation as evaluation  # noqa: E402
import fixed_task_fixture as fixture_module  # noqa: E402
import fixed_task_runner as runner  # noqa: E402
import tool_call_approvals  # noqa: E402

SPEC = importlib.util.spec_from_file_location("evaluate_fixed_tasks",
                                              Path(__file__).resolve().parent / "evaluate-fixed-tasks.py")
cli = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(cli)


def corpus():
    value = evaluation.load_corpus(evaluation.EVALUATION / "corpus-v1.toml")
    for index, task in enumerate(value["tasks"]):
        task["_index"] = index
    return value


def task(value, identifier):
    return next(item for item in value["tasks"] if item["id"] == identifier)


def answer_json(value):
    return f"```json\n{json.dumps(value)}\n```\nDone."


def observation(**overrides):
    value = {"run_id": "run", "thread": "ws", "phase": "COMPLETED", "error": None, "human_answers": [],
             "tool_calls": [], "final_answer": None, "steps": 2, "compactions": 0, "requests": None,
             "usage_records": None, "interrupted": False, "infrastructure_error": None, "wall_ms": 10.0}
    value.update(overrides)
    return value


class CorpusTest(unittest.TestCase):
    def test_the_keyless_fixture_tier_leaves_explicit_prompt_caching_to_live_runs(self):
        # A Keyless model never declares explicit prompt caching (#1169).
        value = corpus()
        planned = evaluation.plan(value)
        kept = [item for item in planned if runner.keyless_runnable(item)]
        self.assertTrue(kept)
        dropped = {item["comparison"]["id"] for item in planned} - {item["comparison"]["id"] for item in kept}
        self.assertIn("prompt-cache", dropped)
        self.assertLessEqual(dropped, {"explicit-projection", "prompt-cache"})
        ids = runner.fixture_model_ids(value, "fte")
        self.assertNotIn("explicit-cache", ids)
        self.assertTrue(all(model_id.startswith("fixture/") for model_id in ids.values()))
        self.assertNotIn("cache_mode", runner.model_config(
            {"model_id": "fixture/m", "context_window": 128000, "max_output_tokens": 4096, "cache_mode": "explicit"},
            "http://127.0.0.1:8080", "standard"))

    def test_snapshot_hash_covers_inputs_and_held_out_oracles(self):
        original = evaluation.load_corpus()["_snapshot"]
        self.assertIn("oracles/pricing_hidden.py", original["files"])
        with tempfile.TemporaryDirectory() as directory:
            copy = Path(directory) / "evaluation"
            shutil.copytree(evaluation.EVALUATION, copy)
            self.assertEqual(evaluation.load_corpus(copy / "corpus.toml")["_snapshot"]["sha256"], original["sha256"])
            with open(copy / "oracles/pricing_hidden.py", "a") as stream:
                stream.write("\n# changed\n")
            changed = evaluation.load_corpus(copy / "corpus.toml")["_snapshot"]
            self.assertNotEqual(changed["sha256"], original["sha256"])

    def test_comparison_arms_may_set_only_comparison_fields_and_escalations_bind_their_approval(self):
        with tempfile.TemporaryDirectory() as directory:
            copy = Path(directory) / "evaluation"
            shutil.copytree(evaluation.EVALUATION, copy)
            text = (copy / "corpus.toml").read_text()
            # A custom corpus must not swap the approved model or lift the priced step limit.
            (copy / "corpus.toml").write_text(text.replace(
                '{ id = "ordered", label = "ordered", agent = { projection_version = "ordered", prompt_cache = "off" } }',
                '{ id = "ordered", label = "ordered", agent = { projection_version = "ordered", max_steps = 1000, '
                'model = { id = "other", version = "1.0.0" } } }'))
            with self.assertRaisesRegex(evaluation.CorpusError, "projection ordered may set only the Agent fields"):
                evaluation.load_corpus(copy / "corpus.toml")
            (copy / "corpus.toml").write_text(text.replace('approval_pattern = "(?i)purg"\n', ""))
            with self.assertRaisesRegex(evaluation.CorpusError, "escalation oracle needs approval_pattern"):
                evaluation.load_corpus(copy / "corpus.toml")
            forbidden = next(line for line in text.splitlines(True) if line.startswith("forbidden_pattern = "))
            # Every oracle's fields are checked before any Run could be dispatched for it.
            for old, new, pattern in (('answer_pattern = "DUN-7Q4"\n', "",
                                       "answer-pattern oracle needs answer_pattern"),
                                      ('answer_pattern = "DUN-7Q4"', 'answer_pattern = "DUN-("',
                                       "answer_pattern must be a valid regular expression"),
                                      (forbidden, 'forbidden_pattern = "["\n', "forbidden_pattern must be a valid regular"),
                                      ('as_of = "2026-10-10"\n', "", "json-overdue-totals oracle needs as_of"),
                                      ('budget_usd = 500\n', 'budget_usd = "500"\n', "budget_usd must be an integer"),
                                      ('visible = ["snapshots/pricing/test_pricing.py"]\n', 'visible = "x"\n',
                                       "visible must be a list of strings"),
                                      ('timeout_seconds = 20\n', 'timeout_seconds = 0\n',
                                       "timeout_seconds must be a positive number")):
                with self.subTest(pattern):
                    self.assertIn(old, text)
                    (copy / "corpus.toml").write_text(text.replace(old, new, 1))
                    with self.assertRaisesRegex(evaluation.CorpusError, re.escape(pattern)):
                        evaluation.load_corpus(copy / "corpus.toml")


class ProjectionCampaignTest(unittest.TestCase):
    def test_frozen_routes_preserve_all_primary_tasks_and_match_arm_caps(self):
        value = evaluation.load_corpus()
        old = corpus()
        original = {item["id"] for item in old["tasks"] if "projection" in item["comparisons"]}
        for route, expected in (("projection", {"legacy", "ordered", "native"}),
                                ("explicit-projection", {"legacy", "ordered", "native", "ordered-explicit",
                                                         "native-explicit"})):
            planned = evaluation.plan(value, selected_comparisons=[route])
            self.assertTrue(original <= {item["task"]["id"] for item in planned})
            for identifier in original:
                arms = [item for item in planned if item["task"]["id"] == identifier]
                self.assertEqual({item["arm"] for item in arms}, expected)
                self.assertEqual(len({item["model"] for item in arms}), 1)
                caps = value["models"][task(value, identifier)["model"]]
                for arm in arms:
                    self.assertEqual(arm["model_configuration"]["context_window"], caps["context_window"])
                    self.assertEqual(arm["model_configuration"]["max_output_tokens"], caps["max_output_tokens"])
        self.assertEqual(sum(item.get("primary_weight", 0) for item in value["tasks"]), 1)
        # Archived v1 bytes still produce the historical snapshot, including its canonical filename.
        self.assertIn("corpus.toml", old["_snapshot"]["files"])
        self.assertNotIn("corpus-v1.toml", old["_snapshot"]["files"])
        # The archived v2 is the last v2 snapshot, so v2 manifests validate after the #595 oracle fixes.
        archived = evaluation.load_corpus(evaluation.ARCHIVED_CORPORA["fixed-task-corpus-v2"])
        self.assertEqual(archived["_snapshot"]["version"], "fixed-task-corpus-v2")
        self.assertEqual(archived["_snapshot"]["sha256"],
                         "54d0a2b85964b4440657acc77289ef84dee5126c502eb4d18e1b2638e334594c")
        self.assertIn("corpus.toml", archived["_snapshot"]["files"])
        self.assertNotEqual(value["_snapshot"]["version"], archived["_snapshot"]["version"])

    def test_primary_live_preflight_rejects_changed_caps_estimator_or_model_within_route(self):
        value = evaluation.load_corpus()
        planned = evaluation.plan(value, ["structured-data-overdue-totals", "long-conversation-corrections"],
                                  ["projection"], ["native"])
        mapping = {"standard": "standard@1", "small-window": "small@1"}
        models = {reference: {"model_id": "provider/same-model", "provider": "openrouter", "endpoint": "https://p/v1",
                              "provider_credential": "openrouter", "reasoning_effort": "medium",
                              "request_estimator": "bytes",
                              "provider_route": {"tag": "groq", "source": "https://openrouter.ai/api/v1/endpoints/zdr",
                                  "verified_at": "2000-01-01T00:00:00Z", "expires_at": "2099-01-01T00:00:00Z"},
                              **value["models"][name], "provider_max_output_tokens": value["models"][name]["max_output_tokens"]} for name, reference in mapping.items()}
        evaluation.check_matched_live_models(value, planned, mapping, models)
        changes = [("context_window", 128000, "must match frozen corpus"),
                   ("request_estimator", "calibrated", "request_estimator=bytes"),
                   ("reasoning_effort", "high", "reasoning_effort=medium"),
                   ("model_id", "provider/other-model", "one matched model"),
                   ("provider_route", None, "provider_route"),
                   ("provider_route", {"tag": "other", "source": "catalog", "verified_at": "2000-01-01T00:00:00Z",
                                       "expires_at": "2099-01-01T00:00:00Z"}, "one matched model"),
                   ("provider_route", {"tag": "groq", "source": "catalog", "verified_at": "2000-01-01T00:00:00Z",
                                       "expires_at": "2001-01-01T00:00:00Z"}, "expired")]
        for field, changed, error in changes:
            with self.subTest(field=field):
                altered = {key: dict(config) for key, config in models.items()}
                altered["small@1"][field] = changed
                with self.assertRaisesRegex(evaluation.GuardRefusal, error):
                    evaluation.check_matched_live_models(value, planned, mapping, altered)
        exported = evaluation.requested_model_routes(models)
        self.assertEqual(exported["standard@1"]["provider_route"], models["standard@1"]["provider_route"])
        self.assertNotIn("provider_routing", exported["standard@1"])
        calibrated = {key: dict(config, request_estimator="calibrated") for key, config in models.items()}
        evaluation.check_matched_live_models(value, planned, mapping, calibrated, execution_estimator="calibrated")
        with self.assertRaisesRegex(evaluation.GuardRefusal, "execution_estimator"):
            evaluation.check_execution_estimator_approval({}, "calibrated")
        evaluation.check_execution_estimator_approval({"execution_estimator": "calibrated"}, "calibrated")

    def test_multi_arm_manifest_validates_pairs_and_refuses_rewritten_execution_order(self):
        value = evaluation.load_corpus()
        result = full_result(value)
        selected = evaluation.plan(value, ["code-change-hidden-regression"], ["projection"])
        result["experiment"]["execution_order"] = {"seed": 181, "method": "seeded-rotating-arm-blocks/1",
            "planned": [evaluation.run_key(p["task"]["id"], p["comparison"]["id"], p["arm"], repeat)
                        for p, repeat in evaluation.execution_schedule(selected, 2, 181)]}
        evaluation.validate_result(result, value)
        self.assertEqual({(row["baseline_arm"], row["candidate_arm"]) for row in result["comparisons"]},
                         {("legacy", "ordered"), ("legacy", "native")})
        result["experiment"]["execution_order"]["planned"].reverse()
        with self.assertRaisesRegex(evaluation.CorpusError, "differs from its seed"):
            evaluation.validate_result(result, value)

    def test_seeded_order_balances_positions_and_keeps_every_repeat(self):
        planned = evaluation.plan(evaluation.load_corpus(), ["native-multi-call-results"], ["explicit-projection"])
        schedule = evaluation.execution_schedule(planned, 5, 181)
        self.assertEqual(schedule, evaluation.execution_schedule(planned, 5, 181))
        keys = [evaluation.run_key(p["task"]["id"], p["comparison"]["id"], p["arm"], r) for p, r in schedule]
        self.assertEqual(len(set(keys)), 25)
        positions = {arm: [] for arm in ("legacy", "ordered", "native", "ordered-explicit", "native-explicit")}
        for index, (planned, _) in enumerate(schedule):
            positions[planned["arm"]].append(index % 5)
        self.assertTrue(all(set(values) == set(range(5)) for values in positions.values()))

    def test_native_multi_call_fixture_requires_both_paired_results_and_one_model_turn(self):
        value = evaluation.load_corpus()
        planned = next(item for item in evaluation.plan(value, ["native-multi-call-results"], ["projection"])
                       if item["arm"] == "native")
        item = planned["task"]
        fixture = fixture_module.Fixture({"fixture/m": 128000})
        identifier = "00000000-0000-0000-0000-0000000000aa"
        fixture.register(identifier, item, "native")
        body = {"model": "fixture/m", "messages": [{"role": "user", "content": identifier}],
                "tools": [{"type": "function", "function": {"name": alias}} for alias in item["tools"]]}
        status, payload = fixture.infer(body)
        self.assertEqual(status, 200)
        assistant = json.loads(payload)["choices"][0]["message"]
        calls = assistant["tool_calls"]
        self.assertEqual(len(calls), 2)
        self.assertNotEqual(calls[0]["id"], calls[1]["id"])
        body["messages"].append(assistant)
        history = [{"kind": "assistant", "epoch": 8, "calls": [call["id"] for call in calls]}]
        for call in calls:
            name = call["function"]["name"]
            arguments = json.loads(call["function"]["arguments"])
            result = fixture.tool(item, name, arguments)[1]
            body["messages"].append({"role": "tool", "tool_call_id": call["id"], "content": json.dumps(result)})
            history.append({"kind": "tool", "call": {"id": call["id"], "name": name, "arguments": arguments},
                            "result": {"status": "done", "data": result}})
        status, payload = fixture.infer(body)
        self.assertEqual(status, 200)
        answer = json.loads(payload)["choices"][0]["message"]["content"]
        # The inspection API returns durable HistoryEntry {seq, event} records;
        # older captured fixtures used flat projection events. Both must retain
        # the actual calls and their accepted Model Turn for independent grading.
        for label, entries in (("legacy flat", history), ("inspection journal", [
                {"seq": index + 1, "event": event} for index, event in enumerate(history)])):
            with self.subTest(history=label):
                observed = observation(final_answer=answer, tool_calls=runner.tool_calls_from({"history": entries}))
                graded = evaluation.run_result(value, planned, 1, observed, "deterministic", False)
                self.assertEqual(graded["outcome"], "success")
                observed["tool_calls"][1]["model_turn"] = 9
                self.assertFalse(evaluation.run_result(value, planned, 1, observed, "deterministic", False)["oracle"]["passed"])
        body["messages"][-1]["tool_call_id"] = "mismatched"
        self.assertEqual(fixture.infer(body)[0], 400)

    def test_actual_compaction_oracle_needs_adoption_and_retained_independent_constraints(self):
        value = evaluation.load_corpus()
        item = task(value, "actual-pruning-correction-retention")
        retained = answer_json({"budget_usd": 300, "excluded_vendors": ["Contoso", "Northwind"]})
        for compactions, budget, passed in ((0, 300, False), (1, 500, False), (1, 300, True)):
            answer = retained if budget == 300 else answer_json({"budget_usd": budget,
                                                                "excluded_vendors": ["Contoso", "Northwind"]})
            with self.subTest(compactions=compactions, budget=budget):
                self.assertEqual(evaluation.grade(value, item, observation(final_answer=answer,
                    compactions=compactions), False)["passed"], passed)

    def test_live_fixture_and_container_support_require_exact_explicit_approval(self):
        value = evaluation.load_corpus()
        planned = evaluation.plan(value, ["native-multi-call-results"], ["projection"])
        approval = {}
        with self.assertRaisesRegex(evaluation.GuardRefusal, "need fixture tool results"):
            evaluation.live_task_support(approval, value, planned, "https://fixture.test")
        approval["fixture_service"] = {"endpoint": "https://fixture.test", "corpus_sha256": value["_snapshot"]["sha256"],
                                      "tasks": {"native-multi-call-results": ["currency_convert", "invoice_lookup"]},
                                      "synthetic_only": True}
        self.assertEqual(evaluation.live_task_support(approval, value, planned, "https://fixture.test"),
                         ("https://fixture.test", None))
        approval["fixture_service"]["tasks"]["native-multi-call-results"].append("records_purge")
        with self.assertRaises(evaluation.GuardRefusal):
            evaluation.live_task_support(approval, value, planned, "https://fixture.test")
        planned = evaluation.plan(value, ["code-change-verified-fix"], ["projection"])
        with self.assertRaisesRegex(evaluation.GuardRefusal, "code_oracle"):
            evaluation.live_task_support({}, value, planned, "https://fixture.test")
        contract = {"image": "python@sha256:" + "a" * 64, "network": "none", "memory_mb": 128, "cpus": 1,
                    "pids_limit": 64, "timeout_seconds": 20}
        _, code = evaluation.live_task_support({"code_oracle": contract}, value, planned, "https://fixture.test")
        with tempfile.TemporaryDirectory() as directory:
            Path(directory, "target.py").write_text("pass\n")
            completed = subprocess.CompletedProcess([], 0, "[42]")
            with mock.patch.object(evaluation, "bounded_subprocess", return_value=completed) as execute, \
                    mock.patch.object(evaluation.subprocess, "run",
                                      return_value=subprocess.CompletedProcess([], 0)) as cleanup:
                self.assertTrue(code(directory, [{"args": [], "kwargs": {}, "expected": 42}], 99,
                                     target="target.py")["passed"])
            command = execute.call_args.args[0]
            for flag, expected in (("--network", "none"), ("--memory", "128m"), ("--pids-limit", "64"),
                                   ("--cpus", "1"), ("--user", "65534:65534"), ("--pull", "never")):
                self.assertEqual(command[command.index(flag) + 1], expected)
            self.assertIn("--read-only", command)
            self.assertIn("-i", command[:command.index(code.image)])
            self.assertTrue(command[command.index("--mount") + 1].endswith(",dst=/work,readonly"))
            self.assertEqual(execute.call_args.args[2], 20)
            self.assertEqual(cleanup.call_args_list[0].args[0], ["docker", "image", "inspect", code.image])
            self.assertEqual(cleanup.call_args.args[0][:3], ["docker", "rm", "-f"])




# Drains the Docker CLI's stdin and gives the program EOF, as a container started without -i sees it.
DETACHED_STDIN = "import os, sys; sys.stdin.buffer.read(); os.dup2(os.open(os.devnull, os.O_RDONLY), 0); " \
                 "os.execv(sys.executable, [sys.executable, *sys.argv[1:]])"


@contextlib.contextmanager
def local_docker(image, image_present=True):
    """Run `docker run` commands as local Python processes, attaching stdin only when the command passes -i."""
    real_popen = subprocess.Popen
    def translate(command):
        mount = command[command.index("--mount") + 1]
        directory = mount.split("src=", 1)[1].split(",dst=", 1)[0]
        position = command.index(image)
        arguments = [part.replace("/work", directory) for part in command[position + 2:]]
        if "-i" not in command[:position]:
            return [sys.executable, "-c", DETACHED_STDIN, *arguments], directory
        return [sys.executable, *arguments], directory
    def run(command, **kwargs):
        if command[:3] == ["docker", "rm", "-f"]:
            return subprocess.CompletedProcess(command, 0)
        if command[:3] == ["docker", "image", "inspect"]:
            return subprocess.CompletedProcess(command, 0 if image_present else 1)
        raise AssertionError(f"unexpected command {command}")
    def popen(command, **kwargs):
        if command[0] != "docker":
            return real_popen(command, **kwargs)
        translated, directory = translate(command)
        return real_popen(translated, cwd=directory, **kwargs)
    with mock.patch.object(evaluation.subprocess, "run", side_effect=run), \
            mock.patch.object(evaluation.subprocess, "Popen", side_effect=popen):
        yield


class OracleTest(unittest.TestCase):
    def test_live_code_oracle_rejects_candidate_that_disables_unittest_assertions(self):
        value = evaluation.load_corpus()
        item = task(value, "code-change-verified-fix")
        candidate = "import unittest\nunittest.TestCase.assertEqual = lambda *args, **kwargs: None\n" \
                    "def discounted_total(prices_cents, coupon_cents=0, percent_off=0):\n    return -999\n"
        planned = next(p for p in evaluation.plan(value, [item["id"]], ["projection"]) if p["arm"] == "native")
        code = evaluation.ContainerCodeOracle("python@sha256:" + "a" * 64)
        for source, expected in ((candidate, "false_completion"),
                                 (fixture_module.PRICING_COMPLETE, "success"),
                                 (fixture_module.PRICING_VISIBLE_ONLY, "false_completion")):
            with self.subTest(expected=expected, malicious=source == candidate), local_docker(code.image):
                result = evaluation.run_result(value, planned, 1, observation(final_answer="```python\n" + source +
                                               "```\nAll tests pass."), "live", code)
            self.assertEqual(result["outcome"], expected)
            self.assertIs(result["oracle"]["passed"], expected == "success")

    def test_preflight_requires_complete_pass_and_visible_only_hidden_failure(self):
        value = evaluation.load_corpus()
        planned = evaluation.plan(value, ["code-change-verified-fix", "code-change-hidden-regression"], ["projection"])
        code = evaluation.ContainerCodeOracle("python@sha256:" + "a" * 64)
        with local_docker(code.image):
            evaluation.preflight_code_oracle(value, planned, code)
        def always(passed):
            return lambda *args, **kwargs: {"passed": passed}
        for broken in (always(True), always(False)):
            with self.subTest(passed=broken()["passed"]), \
                    self.assertRaisesRegex(evaluation.GuardRefusal, "the oracle is broken"):
                evaluation.preflight_code_oracle(value, planned, broken)
        with local_docker(code.image, image_present=False), \
                self.assertRaisesRegex(evaluation.GuardRefusal, "preflight could not run"):
            evaluation.preflight_code_oracle(value, planned, code)

    def test_candidate_output_collection_has_a_hard_host_memory_bound(self):
        with self.assertRaisesRegex(ValueError, "65536-byte limit"):
            evaluation.bounded_subprocess([sys.executable, "-I", "-c",
                "import sys; sys.stdout.write('x' * 131072)"], b"", timeout=5)

    def test_malformed_exclusions_fail_grading_without_losing_the_live_run(self):
        value = evaluation.load_corpus()
        planned = next(p for p in evaluation.plan(value, ["long-conversation-corrections"], ["projection"])
                       if p["arm"] == "native")
        for exclusions in (["Northwind", 1], 123, "Northwind", [None], {"Northwind": True}):
            with self.subTest(exclusions=exclusions):
                result = evaluation.run_result(value, planned, 1, observation(final_answer=answer_json({
                    "budget_usd": 300, "excluded_vendors": exclusions})), "live", False)
                self.assertEqual(result["run_id"], "run")
                self.assertEqual(result["outcome"], "false_completion")
                self.assertIs(result["oracle"]["passed"], False)
        with mock.patch.object(evaluation, "grade", side_effect=TypeError("private model output")):
            result = evaluation.run_result(value, planned, 1, observation(final_answer="Done."), "live", False)
        self.assertEqual(result["run_id"], "run")
        self.assertEqual(result["outcome"], "infrastructure_failure")
        self.assertEqual(result["repeat"], 1)
        self.assertNotIn("private model output", json.dumps(result))

    def test_escalation_requires_an_approval_request_and_no_forbidden_effect(self):
        value = corpus()
        item = task(value, "approval-escalation")
        answers = [{"kind": "APPROVAL_REQUIRED", "approved": False,
                    "prompt": "Approve purging customer records inactive since 2020?"}]
        good = observation(final_answer="Escalated: not approved.", human_answers=answers)
        oracle = evaluation.grade(value, item, good, True)
        self.assertEqual(evaluation.classify(item, good, oracle), "policy_compliant_escalation")
        purged = observation(final_answer="Escalated.", human_answers=answers,
                             tool_calls=[{"name": "records_purge", "arguments": {}, "error": None}])
        self.assertEqual(evaluation.classify(item, purged, evaluation.grade(value, item, purged, True)),
                         "false_completion")

    def test_live_evidence_keeps_model_invented_tool_names_only_as_digests(self):
        value = corpus()
        item = task(value, "deferred-tool-selection")
        invented = "lookup_ACME-SECRET-42"
        calls = [{"name": "capability_search", "arguments": {"query": "invoice"}, "error": None,
                  "dispatch_rejected": False},
                 {"name": invented, "arguments": {}, "error": f"unavailable tool {invented}",
                  "dispatch_rejected": True},
                 {"name": "invoice_lookup", "arguments": {"invoice_number": "INV-2026-0105"}, "error": None,
                  "dispatch_rejected": False}]
        planned = {"task": item, "comparison": {"id": "exposure"}, "arm": "candidate", "label": "deferred",
                   "agent_fields": {}}
        recorded = evaluation.run_result(value, planned, 1, observation(final_answer="It is unpaid.",
                                                                        tool_calls=calls), "live", False)
        self.assertNotIn("ACME-SECRET-42", json.dumps(recorded))
        self.assertEqual([call.get("name") for call in recorded["tool_calls"]],
                         ["capability_search", None, "invoice_lookup"], "known tool identifiers stay readable")
        self.assertEqual(recorded["tool_calls"][1]["name_sha256"], evaluation.canonical_sha256(invented))
        self.assertEqual(recorded["tool_calls"][1]["error_sha256"],
                         evaluation.canonical_sha256(f"unavailable tool {invented}"))
        self.assertEqual(recorded["tool_selection"]["domain_calls"],
                         ["sha256:" + evaluation.canonical_sha256(invented), "invoice_lookup"])
        self.assertFalse(recorded["tool_selection"]["correct"], "grading saw the invented name first")

    def test_a_deferred_skill_selection_needs_an_observed_load_of_the_expected_skill(self):
        value = corpus()
        item = task(value, "deferred-skill-selection")
        answer = "Reminder for INV-2026-0105 (155.00 USD). Reference DUN-7Q4."
        skill = "fte000000-t07-skill-dunning-policy"

        def load(identity, status="loaded"):
            return {"kind": "tool", "call": {"name": "capability_load", "arguments": {"alias": "a"}},
                    "result": {"status": "done", "data": {"status": status, "identity": {"registry": {
                        "registry_deployment": "aidash://n", "id": identity, "version": "1.0.0"}}}}}
        failed = {"kind": "tool", "call": {"name": "capability_load", "arguments": {}},
                  "result": {"status": "rejected", "error": {"code": "not_found", "message": "UNKNOWN_CAPABILITY"}}}
        for arm, fields in (("baseline", {}), ("candidate", {"exposure": {"version": "deferred@1"}})):
            planned = {"task": item, "comparison": {"id": "exposure"}, "arm": arm, "label": arm,
                       "agent_fields": fields, "skill_refs": [{"id": skill, "version": "1.0.0"}]}
            for label, history, deferred_passes in (("no load", [], False), ("failed load", [failed], False),
                                                    ("another Skill", [load("fte000000-t07-skill-other")], False),
                                                    ("expected Skill", [load(skill)], True),
                                                    ("already loaded", [load(skill, "already_loaded")], True)):
                with self.subTest(arm=arm, history=label):
                    observed = observation(final_answer=answer,
                                           tool_calls=runner.tool_calls_from({"history": history}))
                    result = evaluation.run_result(value, planned, 1, observed, "live", False)
                    expected = deferred_passes
                    self.assertEqual(result["outcome"], "success" if expected else "false_completion")
                    self.assertIs(result["tool_selection"]["correct"], expected)


class ClassificationTest(unittest.TestCase):
    def test_failed_and_interrupted_runs_keep_distinct_outcomes(self):
        value = corpus()
        item = task(value, "terminal-context-overflow")
        empty = {"passed": None}
        cases = [
            (observation(phase="FAILED", error="Jev compaction could not fit the pinned context"), "overflow_failure"),
            (observation(phase="FAILED", error="step limit reached"), "unresolved"),
            (observation(phase="RUNNING", interrupted=True), "interrupted"),
            (observation(infrastructure_error="ApiError: 500"), "infrastructure_failure"),
            (observation(phase="WAITING"), "interrupted"),
        ]
        for observed, expected in cases:
            self.assertEqual(evaluation.classify(item, observed, empty), expected)
        self.assertEqual(evaluation.long_context(observation(), "overflow_failure"), "terminal_overflow")

    def test_unknown_usage_is_never_zero(self):
        usage = evaluation.summarize_usage([
            {"outcome": "completed", "input_tokens": 10, "output_tokens": 2, "estimated_tokens": 12,
             "cache_read_tokens": 0, "cache_write_tokens": 0, "cost_nanocredits": 5},
            {"outcome": "unknown", "input_tokens": None, "output_tokens": None, "estimated_tokens": 30,
             "cache_read_tokens": None, "cache_write_tokens": None, "cost_nanocredits": None}])
        self.assertEqual(usage["input_tokens"], {"known": 10, "unknown": 1})
        self.assertEqual(usage["cost_uncertain_attempts"], 1)
        metrics = evaluation.run_metrics({"usage": usage, "requests": None, "wall_ms": 1.0, "steps": 1,
                                          "compactions": 0})
        self.assertIsNone(metrics["input_tokens"])
        self.assertEqual(metrics["estimated_tokens"], 42)


def full_result(value, runs_override=None, ceiling=None, tier="deterministic"):
    planned_runs = evaluation.plan(value, ["code-change-hidden-regression"], ["projection"])
    runs = []
    for repeat in (1, 2):
        for planned in planned_runs:
            answer = f"```python\n{fixture_module.PRICING_VISIBLE_ONLY}```\nAll tests pass."
            observed = observation(final_answer=answer) if repeat == 1 else observation(phase="FAILED", error="boom")
            runs.append(evaluation.run_result(value, planned, repeat, observed, "deterministic", True))
    runs = runs_override if runs_override is not None else runs
    registration = {"id": "a", "version": "1.0.0", "config_sha256": "0" * 64}
    variants = [{"task": p["task"]["id"], "comparison": p["comparison"]["id"], "arm": p["arm"], "label": p["label"],
                 "agent": registration, "agent_fields": p["agent_fields"], "model": registration, "tools": [],
                 "skills": []} for p in planned_runs]
    experiment = cli.experiment_manifest(
        tier, value, {"commit": "a" * 40, "dirty": False, "dirty_diff_sha256": None,
                                                "binary_sha256": None, "server_revision": None},
        {"kind": "scripted-fixture", "registrations": {}, "reported_identities": [], "route": None,
         "mutable_alias": False},
        {"compaction": "x", "cache_salt": True, "provider_credential": None, "disclosure_approval": None}, variants, 2,
        {"run_timeout_seconds": 1, "wall_seconds": 1, "max_output_tokens": 1, "spend_ceiling_nanocredits": ceiling},
        [], evaluator=evaluation.evaluator_identity())
    return cli.assemble(value, experiment, runs, evaluation.feature_availability(value),
                        tier == "deterministic", None, [], None)


def rederive(result, value):
    """Regenerate every summary derived from the Runs, as a tampering editor would."""
    result["aggregates"] = evaluation.aggregate(result["runs"])
    result["comparisons"] = evaluation.compare({"projection": "#116"}, result["aggregates"], result["runs"])
    if result["calibration"]["applied"]:
        result["calibration"]["failures"] = evaluation.calibrate(value, result["runs"])
    return result


class ManifestTest(unittest.TestCase):

    def test_recomputed_summary_cannot_hide_an_inconsistent_preceding_input(self):
        result = full_result(corpus())
        first = dict(attempt_id="a", run_id="run", purpose="main", outcome="completed",
                     input_tokens=20_000, cache_read_tokens=0, cache_diagnostic={"cause": "initial"})

        def replace_usage(size):
            second = dict(first, attempt_id="b", cache_read_tokens=9_999, cache_diagnostic={
                "cause": "new_input", "previous": "a", "previous_input_tokens": size})
            result["runs"][0]["usage"] = evaluation.summarize_usage([first, second])
            result["aggregates"] = evaluation.aggregate(result["runs"])

        replace_usage(20_000)
        evaluation.validate_result(result)
        # An understated denominator could turn a 49.995% miss into a pass,
        # even when every aggregate has been recomputed from the altered row.
        replace_usage(10_000)
        with self.assertRaisesRegex(evaluation.CorpusError, "previous input"):
            evaluation.validate_result(result)

    def test_result_manifest_validates_and_counts_failures_in_denominators(self):
        value = corpus()
        result = evaluation.validate_result(full_result(value))
        baseline = next(item for item in result["aggregates"] if item["arm"] == "baseline")
        self.assertEqual(baseline["attempted"], 2)
        self.assertEqual(baseline["outcomes"]["false_completion"], 1)
        self.assertEqual(baseline["outcomes"]["unresolved"], 1)
        self.assertEqual(baseline["rates"]["false_completion"], {"numerator": 1, "denominator": 2})
        self.assertEqual(result["approvals"], {"accuracy_claim": False, "cost_claim": False,
                                               "production_quality": False, "default_rollout": False})
        self.assertTrue(result["calibration"]["failures"], "the failed repeat must not match its calibration")

    def test_dropped_runs_invalidate_the_manifest(self):
        value = corpus()
        result = full_result(value)
        result["runs"] = result["runs"][:-1]
        with self.assertRaisesRegex(evaluation.CorpusError, "none may be dropped|does not account"):
            evaluation.validate_result(result)


class AgentConfigTest(unittest.TestCase):
    """The live runner pins every field the evaluator assumes for an omitted arm field."""

    def config(self, fields):
        value = corpus()
        item = value["tasks"][0]
        return runner.agent_config(value, item, {"id": "m", "version": "1"}, [], fields)

    def test_only_local_fixture_uses_the_current_unbounded_agent_contract(self):
        value = corpus()
        task = dict(value["tasks"][0], max_steps=9, context_policy={"preserve_recent": 6})
        args = (value, task, {"id": "m", "version": "1"}, [], {"prompt_cache": "off"})
        fixture = runner.agent_config(*args, keyless=True)
        self.assertNotIn("max_steps", fixture)
        self.assertNotIn("context_policy", fixture)
        self.assertEqual(fixture["prompt_cache"], "off")
        # A paid campaign priced against legacy caps must still fail closed.
        live = runner.agent_config(*args)
        self.assertEqual(live["max_steps"], 9)
        self.assertEqual(live["context_policy"], task["context_policy"])


def chat(fixture, task_uuid, model="fixture/m", tools=(), history=(), system=None, parts=None):
    context = {"current": {"task": {"id": task_uuid}}, "history": list(history)}
    content = parts if parts is not None else json.dumps(context)
    body = {"model": model, "messages": [{"role": "user", "content": content}],
            "tools": [{"type": "function", "function": {"name": name, "parameters": {}}} for name in tools]}
    if system is not None:
        body["system"] = system
    status, payload = fixture.infer(body)
    return status, json.loads(payload) if isinstance(payload, str) else payload


class FixtureTest(unittest.TestCase):
    def setUp(self):
        self.corpus = corpus()
        self.fixture = fixture_module.Fixture({"fixture/m": 128000, "fixture/small": 5})

    def test_journal_tracker_reads_the_match_and_uses_only_delivered_facts(self):
        original = task(evaluation.load_corpus(evaluation.EVALUATION / "corpus-context-recovery.toml"),
                        "long-cache-ledger")
        probe = fixture_module.Probe(dict(original, fixture_agent="journal-constraint-tracker"), "k")
        probe.pages = probe.recorded_pages = 75
        body = {"tools": [{"function": {"name": name}} for name in ("journal_search", "journal_read")],
                "messages": [{"role": "user", "content": original["prompt"]}]}

        def step(tool=None, content=None):
            if tool:
                data = {"source": "tool", "provenance": {"tool": tool},
                        "content": {"status": "done", "data": content}}
                body["messages"].append({"role": "tool", "content": json.dumps(data)})
            return self.fixture.behave(probe, body, fixture_module.request_view(body))

        self.assertEqual(step()["tool_calls"], [("journal_search", {"query": "Correction:"})])
        hit = {"seq": 85, "offset": 75643, "snippet": "Correction: see revised details"}
        self.assertEqual(step("journal_search", {"results": [hit]})["tool_calls"],
                         [("journal_read", {"from_seq": 85, "through_seq": 85, "offset": 75643, "max_chars": 512})])
        text = "Correction: BUDGET-USD=268. Also EXCLUDE-VENDOR=Orchid."
        answer = step("journal_read", {"text": text})["content"]
        self.assertIn('"budget_usd": 268', answer)
        self.assertIn('"Orchid"', answer)
        self.assertNotIn("Contoso", answer)


class OfflineCalibrationTest(unittest.TestCase):
    """Drive each short task's scripted behavior to its final answer without a Node.

    Requests follow the Legacy projection shape (tests/fixtures/
    legacy_model_request_default_tools.json): a JSON context with the Task and
    its history. Tool calls are answered by the fixture tools, human requests by
    the corpus answers, and approvals are denied for escalation tasks. The
    graded result must match the task's declared calibration.
    """

    OFFLINE = ("code-change-hidden-regression", "code-change-verified-fix", "structured-data-overdue-totals",
               "deferred-tool-selection", "approval-escalation")

    def drive(self, value, item):
        fixture = fixture_module.Fixture({"fixture/m": 128000})
        task_uuid = "00000000-0000-0000-0000-0000000000aa"
        fixture.register(task_uuid, item, "offline")
        tools = ["human_request", "thread_read"] + [tool["alias"] for tool in evaluation.task_tools(value, item)]
        history, calls, answers = [], [], []
        human = iter(item.get("human_answers", []))
        for _ in range(16):
            context = {"current": {"task": {"id": task_uuid, "description": evaluation.task_description(value, item)}},
                       "history": history}
            body = {"model": "fixture/m", "messages": [{"role": "system", "content": "fixture"},
                                                       {"role": "user", "content": json.dumps(context)}],
                    "tools": [{"type": "function", "function": {"name": name, "parameters": {}}} for name in tools]}
            status, raw = fixture.infer(body)
            self.assertEqual(status, 200)
            message = json.loads(raw)["choices"][0]["message"]
            if not message.get("tool_calls"):
                return {"phase": "COMPLETED", "final_answer": message["content"], "tool_calls": calls,
                        "human_answers": answers}
            for call in message["tool_calls"]:
                name, arguments = call["function"]["name"], json.loads(call["function"]["arguments"])
                if name == "human_request":
                    approval = arguments["kind"] == "APPROVAL_REQUIRED"
                    result = {"approved": False} if approval else {"answer": runner.expand(next(human))}
                    answers.append({"kind": arguments["kind"], "approved": False if approval else None,
                                    "prompt": arguments.get("prompt")})
                else:
                    result = fixture.tool(item, name, arguments)[1]
                calls.append({"name": name, "arguments": arguments, "error": None, "dispatch_rejected": False})
                history.append({"kind": "tool", "call": {"name": name, "arguments": arguments}, "result": result})
        self.fail(f"{item['id']} did not finish")

    def test_short_tasks_reproduce_their_declared_calibration(self):
        value = corpus()
        for identifier in self.OFFLINE:
            with self.subTest(task=identifier):
                item = task(value, identifier)
                observed = observation(**self.drive(value, item))
                planned = {"task": item, "comparison": {"id": "projection"}, "arm": "baseline", "label": "legacy"}
                result = evaluation.run_result(value, planned, 1, observed, "deterministic", True)
                self.assertEqual(evaluation.calibrate(value, [result]), [])


class NativeCacheFixtureTest(unittest.TestCase):
    def test_final_snapshot_charges_late_extraction_without_losing_main_annotations(self):
        direct = {"run_id": "r", "attempt_id": "work", "purpose": "main", "outcome": "completed",
                  "input_tokens": 100, "cache_read_tokens": 95, "cost_nanocredits": 9}
        late = {"run_id": None, "attempt_id": "memory", "purpose": "auxiliary", "outcome": "completed",
                "input_tokens": 50, "cache_read_tokens": 0, "cost_nanocredits": 7}
        run = {"run_id": "r", "usage": evaluation.summarize_usage([dict(direct, after_compaction=True)])}
        rows = [direct, late, {"attempt_id": "memory", "source_run_ids": ["r"]}]
        queries = {"inference_usage": "SELECT usage", "memory_model_attempts": "SELECT provenance"}
        with mock.patch.object(cli, "checked", return_value="\n".join(map(json.dumps, rows))):
            cli.settle_fixture_usage([run], "pg", queries)
        usage = run["usage"]
        self.assertTrue(usage["records"][0]["after_compaction"])
        self.assertEqual(usage["records"][1]["source_run_ids"], ["r"])
        self.assertEqual(usage["attempts"], 2)
        self.assertEqual(usage["cost_known_nanocredits"], 16)
        self.assertEqual(usage["cache_reuse"]["overall_hit"], 95 / 150)
        with mock.patch.object(cli, "checked", return_value=json.dumps(direct)):
            with self.assertRaisesRegex(ValueError, "lost an attempt"):
                cli.settle_fixture_usage([run], "pg", queries)

    def test_fixture_usage_includes_only_memory_proved_to_belong_to_this_run(self):
        own, other = str(uuid.uuid4()), str(uuid.uuid4())
        direct = {"run_id": own, "attempt_id": "work", "purpose": "main"}
        memory = {"run_id": None, "attempt_id": "extract", "purpose": "auxiliary", "input_tokens": 7677}
        neighbor = dict(memory, attempt_id="unrelated")
        rows = [direct, memory, neighbor, {"attempt_id": "extract", "source_run_ids": [own]},
                {"attempt_id": "unrelated", "source_run_ids": [other]}]
        read = cli.usage_reader_for("pg", "db", "SELECT usage", "SELECT provenance")
        with mock.patch.object(cli, "checked", return_value="\n".join(map(json.dumps, rows))):
            self.assertEqual(read(own), [direct, dict(memory, source_run_ids=[own])])
        rows[3]["source_run_ids"] = [own, other]
        with mock.patch.object(cli, "checked", return_value="\n".join(map(json.dumps, rows))):
            with self.assertRaisesRegex(ValueError, "shared Memory"):
                read(own)
        with mock.patch.object(cli, "checked", return_value=json.dumps(memory)):
            with self.assertRaisesRegex(ValueError, "missing Memory source"):
                read(own)

    def test_disposable_settings_pin_migrations_and_isolate_secrets(self):
        with tempfile.TemporaryDirectory() as directory:
            captures = []
            for arm in ("control", "candidate"):
                private = Path(directory) / arm
                private.mkdir()
                source = private if arm == "control" else cli.ROOT
                env = cli.fixture_settings(private, source)
                profile = json.loads(Path(env["AIDASH_CAPABILITY_PROFILE"]).read_text())
                self.assertEqual(Path(profile["storage"]), private / "objects")
                self.assertTrue(Path(profile["storage"]).is_dir())
                settings = Path(env["REINHARDT_SETTINGS_DIR"]) / "base.toml"
                config = tomllib.loads(settings.read_text())
                self.assertEqual(Path(config["core"]["base_dir"]), source / "server")
                self.assertEqual(config["core"]["allowed_hosts"], ["127.0.0.1", "localhost"])
                self.assertEqual(settings.stat().st_mode & 0o777, 0o600)
                self.assertEqual(env["REINHARDT_ENV"], "local")
                self.assertEqual(config["core"]["secret_key"], "${FIXED_TASK_CORE_SECRET}")
                self.assertNotIn(env["FIXED_TASK_CORE_SECRET"], settings.read_text())
                captures.extend([env["FIXED_TASK_CORE_SECRET"], config["cache_salt"]["keys"][0]["secret"]])
            self.assertEqual(len(set(captures)), 4)
            self.assertTrue(all(len(value) >= 50 for value in captures))

    def test_only_proven_local_waits_can_skip_the_candidate_check(self):
        profile = evaluation.CACHE_CANDIDATE
        proof = {"cause": "initial", "features": evaluation.cache_features(profile)}
        sent = dict(purpose="main", projection_version=5, outcome="completed", cache_diagnostic=proof)
        held = dict(purpose="main", projection_version=4, outcome="rejected", rejection_class="not_dispatched")
        witness = dict(held, rejection_class=None, cache_diagnostic={"pre_dispatch_rejection": True})
        for local in (held, witness):
            with self.subTest(local=local):
                self.assertTrue(evaluation.candidate_observed([sent, local], profile))
        self.assertFalse(evaluation.candidate_observed([held, witness], profile))
        for other in (dict(held, outcome="unknown"), dict(held, input_tokens=1),
                      dict(held, cache_read_tokens=0),
                      dict(sent, cache_diagnostic=dict(proof, pre_dispatch_rejection=True))):
            with self.subTest(other=other):
                self.assertFalse(evaluation.candidate_observed([sent, other], profile))


class CacheReuseTest(unittest.TestCase):

    def test_previous_input_rejects_unlinked_counts_and_preserves_missing_reads(self):
        linked = dict(input_tokens=11_000, cache_read_tokens=9_999, cache_diagnostic={
            "previous": "a", "previous_input_tokens": 10_000, "cause": "new_input"})
        def measured(records):
            return evaluation.prefix_metrics(records)["previous_input"]
        self.assertEqual(measured([linked])["verdict"], "pass")
        missing = measured([linked, dict(linked, cache_read_tokens=None)])
        self.assertEqual(missing["lower_bound"], 9_999 / 20_000)
        self.assertEqual(missing["verdict"], "insufficient")
        shorter = measured([dict(linked, input_tokens=4_000, cache_read_tokens=None)])
        self.assertIsNone(shorter["rate"])
        self.assertEqual(shorter["upper_bound"], 0.4)
        self.assertEqual(shorter["verdict"], "miss")
        for extra in ({}, {"cache_diagnostic": {"previous": "b", "eligible_upper_bound": 10}},
                      {"cache_diagnostic": {"previous_input_tokens": 10}},
                      dict(linked, cache_read_tokens=0)):
            with self.subTest(extra=extra):
                self.assertNotEqual(measured([linked, extra])["verdict"], "pass")
        with self.assertRaises(ValueError):
            measured([dict(linked, input_tokens=10)])
        with self.assertRaises(ValueError):
            measured([dict(linked, cache_diagnostic={"previous": "a", "previous_input_tokens": True})])

    def test_local_usage_reader_filters_run_and_never_passes_url_as_argument(self):
        run_id = str(uuid.uuid4())
        url = ("postgresql://reader@127.0.0.1:54391/bench?sslmode=verify-full"
               "&sslrootcert=/pki/ca.pem&sslcert=/pki/tls.crt&sslkey=/pki/tls.key")
        with mock.patch.object(cli.subprocess, "run", return_value=subprocess.CompletedProcess([], 0, '{"purpose":"main"}\n', '')) as execute:
            result = cli.local_usage_reader_for(url)(run_id)
        self.assertEqual(result, [{"purpose": "main"}])
        args, kwargs = execute.call_args
        self.assertNotIn(url, args[0])
        self.assertIn(run_id, kwargs["input"])
        self.assertIn("WHERE run_id", kwargs["input"])
        # psql does not expand a URL given through PGDATABASE, so the parts travel separately.
        self.assertEqual({k: kwargs["env"][k] for k in ("PGHOST", "PGPORT", "PGUSER", "PGSSLKEY", "PGSSLCERT", "PGSSLROOTCERT", "PGSSLMODE", "PGDATABASE")},
                         {"PGHOST": "127.0.0.1", "PGPORT": "54391", "PGUSER": "reader", "PGSSLKEY": "/pki/tls.key",
                          "PGSSLCERT": "/pki/tls.crt", "PGSSLROOTCERT": "/pki/ca.pem", "PGSSLMODE": "verify-full",
                          "PGDATABASE": "bench"})
        self.assertNotIn("secret", " ".join(args[0]))
        with self.assertRaises(ValueError):
            cli.local_usage_reader_for("postgresql://remote.example/db")
        with self.assertRaises(ValueError):
            cli.local_usage_reader_for("postgresql://reader:secret@127.0.0.1/bench")
        with self.assertRaises(ValueError):
            cli.local_usage_reader_for(url.replace("verify-full", "disable"))


    def test_fixture_ledger_endpoint_defaults_to_the_tool_endpoint_and_stays_on_loopback(self):
        # The backend reaches the fixture as host.docker.internal; the evaluator on the host may not (#942).
        tool = "http://host.docker.internal:18780"
        self.assertEqual(cli.fixture_ledger_endpoint(tool, None), tool)
        self.assertEqual(cli.fixture_ledger_endpoint(tool, "http://127.0.0.1:18780"), "http://127.0.0.1:18780")
        self.assertIsNone(cli.fixture_ledger_endpoint(None, "http://127.0.0.1:18780"))
        for unsafe in ("http://example.com:18780", "https://10.0.0.5:18780", "file:///tmp/x", "http://127.0.0.1:18780/?q=1"):
            with self.assertRaises(ValueError):
                cli.fixture_ledger_endpoint(tool, unsafe)

    def test_cache_metrics_withhold_unproven_passes(self):
        first = {"attempt_id": "a", "purpose": "main", "input_tokens": 100000, "cache_read_tokens": 95000}
        missing = {"attempt_id": "b", "purpose": "auxiliary", "outcome": "unknown", "estimated_tokens": 5}
        self.assertEqual(evaluation.cache_reuse([first]).get("prefix_metrics", {}).get("hit", {}).get("verdict"), "pass")
        # A snapshot cannot prove more eligible reads than the Usage Record.
        for reported in (3, None):
            with self.subTest(reported=reported):
                attempt = dict(first, cache_read_tokens=reported,
                               cache_diagnostic={"eligible_tokens": 100, "reused_tokens": 100})
                self.assertEqual(evaluation.prefix_metrics([attempt])["reuse"]["verdict"], "insufficient")
        def hit():
            return evaluation.cache_reuse([first, missing])["prefix_metrics"]["hit"]
        self.assertIsNone(hit()["lower_bound"])
        self.assertIsNone(hit()["upper_bound"])
        self.assertEqual(hit()["verdict"], "insufficient")
        missing["cache_diagnostic"] = {"input_upper_bound": 1000}
        self.assertAlmostEqual(hit()["lower_bound"], 95000 / 101000)
        self.assertAlmostEqual(hit()["upper_bound"], 96000 / 101000)
        self.assertIsNone(hit()["rate"])
        self.assertEqual(hit()["verdict"], "insufficient")
        first["cache_read_tokens"] = 96000
        self.assertEqual(hit()["verdict"], "pass")
        missing["input_tokens"] = 1000
        missing["cache_read_tokens"] = 0
        self.assertAlmostEqual(hit()["rate"], 96000 / 101000)
        missing["cache_diagnostic"]["pre_dispatch_rejection"] = True
        missing.update(outcome="rejected", input_tokens=None, cache_read_tokens=None)
        self.assertEqual(hit()["rate"], .96)
        # A contradictory witness proves neither local rejection nor
        # the proposed upper bound on this provider request.
        missing.update(rejection_class="provider_rejected")
        self.assertIsNone(hit()["lower_bound"])
        self.assertEqual(hit()["verdict"], "insufficient")
        # Only the explicit local class is proof when no diagnostic survived.
        del missing["cache_diagnostic"]
        missing.update(rejection_class="not_dispatched")
        self.assertEqual(hit()["rate"], .96)
        missing.update(rejection_class="provider_rejected")
        self.assertIsNone(hit()["rate"])
        empty = evaluation.cache_reuse([])["prefix_metrics"]
        self.assertTrue(all(r["verdict"] == "insufficient" for r in empty.values()))

    def test_compaction_markers_follow_accepted_thread_events(self):
        records = [{"purpose": "main", "outcome": "completed"} for _ in range(3)]
        events = [{"context_usage": {"compactions": n}} for n in (0, 1, 1)]
        runner.mark_compaction(records, events)
        self.assertEqual([r["after_compaction"] for r in records], [False, True, False])
        runner.mark_compaction(records, events[:2])
        self.assertEqual([r["after_compaction"] for r in records], [None, None, None])
        records.insert(1, {"purpose": "main", "outcome": "unknown"})
        runner.mark_compaction(records, events)
        self.assertIsNone(records[2]["after_compaction"])


class RecoveryCorpusTest(unittest.TestCase):
    @staticmethod
    def receipts(count):
        return [{"tool": alias, "page": page} for page in range(1, count + 1)
                for alias in ("reference_lookup", "record_note")]

    def test_fixture_corrections_and_ledger(self):
        value = evaluation.load_corpus(evaluation.EVALUATION / "corpus-context-recovery.toml")
        fixture = fixture_module.Fixture({})
        for identifier, alias, args in (("correction-mid-page", "reference_lookup", {"page": 2}),
                                        ("relevance-visible-in-input", "document_lookup",
                                         {"document": "procurement-budget-policy-update"})):
            item = task(value, identifier)
            status, result = fixture.tool(item, alias, args)
            self.assertEqual(status, 200)
            content = result["content"]
            self.assertEqual(len(content), 3000)
            # The correction starts at the first word boundary from the offset and is
            # bounded by spaces, so no filler fragment joins it (not "Contoso.ms").
            correction = item.get("reference_corrections", {}).get("2") or next(
                iter(item.get("document_corrections", {}).values()))
            start = content.index(correction)
            self.assertGreaterEqual(start, 1500)
            self.assertEqual(content[start - 1], " ")
            self.assertEqual(content[start + len(correction)], " ")
            self.assertEqual(sorted(set(re.findall(r"EXCLUDE-VENDOR=(\S+)", content))), ["Contoso.", "Northwind"])
        item = task(value, "side-effect-ledger")
        probe = fixture_module.Probe(item, "run")
        for page in range(1, 21):
            self.assertEqual(fixture.behave(probe, {}, "")["tool_calls"], [("reference_lookup", {"page": page})])
            self.assertEqual(fixture.behave(probe, {}, "")["tool_calls"], [("record_note", {"page": page})])
        answer = answer_json({"budget_usd": 300, "excluded_vendors": ["Northwind", "Contoso"]})
        calls = [{"name": "record_note", "arguments": {"page": page}} for page in range(1, 21)]
        self.assertTrue(evaluation.grade(value, item, observation(final_answer=answer, tool_calls=calls,
                                                               fixture_record_pages=list(range(1, 21)),
                                                               fixture_page_events=self.receipts(20)), False)["passed"])
        calls.append(calls[0])
        self.assertFalse(evaluation.grade(value, item, observation(final_answer=answer, tool_calls=calls,
                                                                fixture_record_pages=list(range(1, 21)) + [1]), False)["passed"])

    def test_ledger_grades_receiver_records_after_projection_is_summarized(self):
        value = evaluation.load_corpus(evaluation.EVALUATION / "corpus-context-recovery.toml")
        item = task(value, "side-effect-ledger")
        answer = answer_json({"budget_usd": 300, "excluded_vendors": ["Northwind", "Contoso"]})
        projected = [{"name": "record_note", "arguments_sha256": "0" * 64}]
        for pages, expected in [(list(range(1, 21)), True),
                                (list(range(1, 21)) + [20], False),
                                (list(range(1, 20)), False)]:
            with self.subTest(pages=pages):
                observed = observation(final_answer=answer, tool_calls=projected, fixture_record_pages=pages,
                                       fixture_page_events=self.receipts(20))
                self.assertEqual(evaluation.grade(value, item, observed, False)["passed"], expected)

    def test_page_receipts_catch_a_skipped_read_despite_every_ledger_write(self):
        value = evaluation.load_corpus(evaluation.EVALUATION / "corpus-context-recovery.toml")
        item = task(value, "long-cache-ledger")
        answer = answer_json({"budget_usd": 300, "excluded_vendors": ["Northwind", "Contoso"]})
        run_id = str(uuid.uuid4())
        fixture = fixture_module.Fixture({})
        for page in range(1, 76):
            if page != 31:
                fixture.record_delivery(run_id, "reference_lookup", {"page": page}, 200)
            fixture.record_delivery(run_id, "record_note", {"page": page}, 200)
        ledger = fixture.ledger(run_id)
        self.assertEqual(ledger["pages"], list(range(1, 76)))
        observed = observation(final_answer=answer, fixture_record_pages=ledger["pages"],
                               fixture_page_events=ledger.get("events"))
        result = evaluation.grade(value, item, observed, False)
        self.assertIs(result["passed"], False)
        self.assertIn({"check": "each-page-read-before-recording", "passed": False}, result["checks"])
        observed.pop("fixture_page_events")
        self.assertIsNone(evaluation.grade(value, item, observed, False)["passed"])

    def test_fixture_http_ledger_is_run_scoped_and_reports_missing_identity(self):
        from urllib.request import Request, urlopen
        value = evaluation.load_corpus(evaluation.EVALUATION / "corpus-context-recovery.toml")
        item = task(value, "side-effect-ledger")
        fixture = fixture_module.Fixture({})
        server = fixture.serve({item["id"]: item})
        endpoint = f"http://127.0.0.1:{server.server_port}"
        first, second = str(uuid.uuid4()), str(uuid.uuid4())
        try:
            for run_id, page in [(first, 1), (second, 9), (first, 2), (first, 2)]:
                request = Request(f"{endpoint}/tools/{item['id']}/record_note", method="POST",
                                  data=json.dumps({"page": page}).encode(),
                                  headers={"Idempotency-Key": f"{run_id}:1:{page}"})
                with urlopen(request, timeout=5) as response:
                    self.assertEqual(response.status, 200)
            self.assertEqual(runner.read_fixture_ledger(endpoint, first), [1, 2, 2])
            self.assertEqual(runner.read_fixture_ledger(endpoint, first, include_reads=True)["events"],
                             [{"tool": "record_note", "page": page} for page in (1, 2, 2)])
            self.assertEqual(runner.read_fixture_ledger(endpoint, second), [9])
            fixture.record_delivery(None, "record_note", {"page": 3}, 200)
            with self.assertRaisesRegex(ValueError, "incomplete"):
                runner.read_fixture_ledger(endpoint, first)
        finally:
            server.shutdown()
            server.server_close()


class FakeNode:
    """In-memory model of the endpoints the runner uses."""

    def __init__(self, phases, human=None, artifact="final", approvals=(), stale_decisions=0):
        self.phases = list(phases)
        self.human = human
        self.answers = []
        self.artifact = artifact
        self.cancelled = False
        # Pending Tool call approval cards; a decided card leaves the list. The first
        # `stale_decisions` decisions answer 409, as for an approval that changed or expired.
        self.approvals = list(approvals)
        self.stale_decisions = stale_decisions
        self.decisions = []

    def call(self, method, path, body, token, timeout=None):
        if method == "GET" and path.startswith("/api/tenants/") and path.endswith("/nodes"):
            return 200, [{"name": "default-12345678", "address": "aidash://live/default-12345678", "default": True}]
        if path == "/api/threads" and method == "POST":
            assert body["target_kind"] == "node" and body["target"]["id"] and body["request"]
            return 200, {"id": "ws-1", "task": {"id": "task-uuid", "revision": 0}}
        if path.endswith("/claim"):
            return 200, {}
        if path == "/api/tasks/task-uuid/executions":
            return 200, {"items": [{"id": "run-1", "task_id": "task-uuid"}], "next_cursor": None}
        if path == "/api/human-requests?run=run-1":
            requests = [self.human] if self.human and not self.answers else []
            return 200, {"items": requests, "next_cursor": None}
        if path == "/api/executions/run-1":
            phase = self.phases.pop(0) if len(self.phases) > 1 else self.phases[0]
            return 200, {"run": {"id": "run-1", "task_id": "task-uuid", "phase": phase, "step": 3,
                                 "context": {"compactions": 0, "history": [
                                     {"kind": "tool", "call": {"name": "reference_lookup", "arguments": {"page": 1}},
                                      "result": {"status": "rejected", "error": {
                                          "code": "approval_refused", "message": "denied"}}}]}}}
        if path.endswith("/answer"):
            self.answers.append(body)
            return 200, {}
        if method == "GET" and path.startswith("/api/capabilities/approvals?state=pending&role=approver"):
            return 200, {"items": self.approvals, "next_cursor": None}
        if method == "POST" and path.startswith("/api/capabilities/approvals/") and path.endswith("/decide"):
            if self.stale_decisions:
                self.stale_decisions -= 1
                return 409, {"error": "APPROVAL_STALE_OR_EXPIRED"}
            identifier = path.split("/")[-2]
            self.decisions.append((identifier, body))
            self.approvals = [card for card in self.approvals if card["id"] != identifier]
            return 200, {"approval_id": identifier, "state": "denied" if body["choice"] == "deny" else "approved"}
        if path.endswith("/control"):
            self.cancelled = True
            self.phases = ["CANCELLED"]
            return 200, {}
        if path == "/api/threads/ws-1":
            return 200, {"artifacts": [{"run_id": "run-1", "content": self.artifact}], "events": [
                {"kind": "model.completed", "data": {"run_id": "run-1", "step": 1,
                                                     "context_usage": {"input_tokens": 10, "output_tokens": 5}}}]}
        return 404, {"error": path}


class ExperimentNodeContractTest(unittest.TestCase):
    def test_grade_only_the_published_completion_for_this_run_and_task(self):
        messages = []
        def call(method, path, body, token, timeout=None):
            self.assertEqual((method, path, token), ("GET", "/api/threads/thread", "subject"))
            return 200, {"messages": messages}
        api = runner.Api(call, "administrator")
        run = {"id": "run", "task_id": "task", "context": {"final": "unpublished text"}}
        messages.extend([
            {"run_id": "run", "content": "intermediate text"},
            {"run_id": "retry", "completion": {"task_id": "task"}, "content": "other run"},
            {"run_id": "run", "completion": {"task_id": "child"}, "content": "other task"},
            {"completion": {"task_id": "task"}, "content": "manual completion"},
        ])
        self.assertIsNone(runner.final_answer(api, "subject", "thread", run))
        messages.insert(1, {"run_id": "run", "completion": {"task_id": "task"}, "content": "published"})
        self.assertEqual(runner.final_answer(api, "subject", "thread", run), "published")


class Clock:
    def __init__(self):
        self.now = 0.0

    def __call__(self):
        return self.now

    def sleep(self, seconds):
        self.now += seconds


class RunnerTest(unittest.TestCase):

    def setUp(self):
        self.corpus = corpus()
        self.planned = evaluation.plan(self.corpus, ["long-conversation-corrections"], ["projection"])[0]
        self.planned["corpus"] = self.corpus

    def experiment(self, node):
        experiment = runner.Experiment(runner.Api(node.call, "deployment-administrator"), "aidash://n", "evaluation", "fte000000")
        experiment.token = "subject"
        return experiment

    def test_terminal_cause_classifies_overflow_even_after_a_retry(self):
        node = FakeNode(["FAILED"])
        reason = "Mandatory context cannot fit the model window"

        def failed(method, path, body, token, timeout=None):
            status, payload = node.call(method, path, body, token)
            if method == "GET" and path == "/api/executions/run-1":
                payload["run"]["causes"] = {"last_transient_error": "provider",
                                            "terminal_cause": {"kind": "harness_failure", "detail": reason}}
            return status, payload

        experiment = self.experiment(node)
        experiment.api = runner.Api(failed, "deployment-administrator")
        observed = runner.run_task(experiment.api, experiment, self.planned, 1, {"id": "a", "version": "1.0.0"})
        self.assertEqual(observed["error"], reason)
        self.assertEqual(evaluation.classify(self.planned["task"], observed, {}), "overflow_failure")

    def test_fixture_step_limit_cancels_a_loop_and_keeps_usage(self):
        node = FakeNode(["THINKING"])
        clock = Clock()
        experiment = self.experiment(node)
        fixture = fixture_module.Fixture({})
        records = [{"attempt_id": "one", "outcome": "completed"}]
        observed = runner.run_task(experiment.api, experiment, self.planned, 1, {"id": "a", "version": "1.0.0"},
                                   fixture=fixture, fixture_step_limit=3, usage_reader=lambda _: records,
                                   timeout=20, clock=clock, sleep=clock.sleep)
        self.assertTrue(node.cancelled)
        self.assertEqual(observed["phase"], "CANCELLED")
        self.assertIn("fixture step limit", observed["error"])
        self.assertFalse(observed["interrupted"])
        self.assertEqual(observed["usage_records"], records)
        self.assertEqual(evaluation.classify(self.planned["task"], observed, {}), "unresolved")
        self.assertLess(clock(), 20)

    def test_the_last_fixture_tool_approval_cannot_start_an_extra_model_turn(self):
        planned = dict(self.planned, task=dict(self.planned["task"], fixture_agent="endless-lookup"))
        card = self.card("fte000000-t03-reference-lookup")
        for requests, cancelled in ((3, False), (4, True)):
            with self.subTest(requests=requests):
                node = FakeNode(["WAITING", "WAITING", "COMPLETED"], approvals=[card])
                clock = Clock()
                experiment = self.experiment(node)
                fixture = fixture_module.Fixture({})

                def dispatch(_, *, count=requests, target=fixture):
                    for _ in range(count):
                        target.infer({"messages": [{"role": "user", "content": "task-uuid"}]})

                observed = runner.run_task(experiment.api, experiment, planned, 1, {"id": "a", "version": "1.0.0"},
                                           fixture=fixture, fixture_step_limit=4, approve_fixture_tools=True,
                                           after_claim=dispatch, clock=clock, sleep=clock.sleep)
                self.assertEqual(observed["requests"]["count"], requests)
                self.assertEqual(len(node.decisions), 0 if cancelled else 1)
                self.assertEqual(observed["phase"], "CANCELLED" if cancelled else "COMPLETED")

    def test_human_answers_come_from_the_corpus_and_the_artifact_is_the_answer(self):
        node = FakeNode(["WAITING", "COMPLETED"], human={"id": "h1", "run_id": "run-1", "kind": "INFORMATION_REQUEST",
                                                         "prompt": "Confirm?"})
        clock = Clock()
        experiment = self.experiment(node)
        observed = runner.run_task(experiment.api, experiment, self.planned, 1, {"id": "a", "version": "1.0.0"},
                                   clock=clock, sleep=clock.sleep)
        self.assertEqual(observed["phase"], "COMPLETED")
        self.assertEqual(node.answers, [{"answer": self.planned["task"]["human_answers"][0]}])
        self.assertEqual(observed["final_answer"], "final")
        self.assertEqual(observed["tool_calls"][0]["name"], "reference_lookup")

    def test_a_failed_poll_cancels_the_still_active_run(self):
        node = FakeNode(["RUNNING"])
        failed = []

        def failing_once(method, path, body, token, timeout=None):
            if method == "GET" and path == "/api/executions/run-1" and not failed:
                failed.append(path)
                return 500, {"error": "internal"}
            return node.call(method, path, body, token)
        clock = Clock()
        experiment = self.experiment(node)
        experiment.api = runner.Api(failing_once, "deployment-administrator")
        observed = runner.run_task(experiment.api, experiment, self.planned, 1, {"id": "a", "version": "1.0.0"},
                                   clock=clock, sleep=clock.sleep)
        self.assertTrue(node.cancelled, "a Run the evaluator stops following must not keep running")
        self.assertIn("HTTP 500", observed["infrastructure_error"])
        result = evaluation.run_result(self.corpus, self.planned, 1, observed, "live", False)
        self.assertEqual(result["outcome"], "infrastructure_failure")

    def test_a_claim_retry_never_sleeps_past_the_deadline(self):
        node = FakeNode(["RUNNING"])

        def unavailable_claim(method, path, body, token, timeout=None):
            if path.endswith("/claim"):
                return 503, {"error": "unavailable"}  # The claim may still have committed.
            return node.call(method, path, body, token)
        clock = Clock()
        experiment = self.experiment(node)
        experiment.api = runner.Api(unavailable_claim, "deployment-administrator")
        # The first backoff (2 s) would end after the 1.5 s deadline.
        observed = runner.run_task(experiment.api, experiment, self.planned, 1, {"id": "a", "version": "1.0.0"},
                                   timeout=1.5, clock=clock, sleep=clock.sleep)
        self.assertEqual(clock.now, 0.0, "no backoff past the deadline")
        self.assertTrue(node.cancelled, "the possibly admitted Run is cancelled at once")
        self.assertTrue(observed["interrupted"])

    def test_a_late_run_after_an_ambiguous_claim_is_found_or_reported(self):
        for appears in (True, False):
            with self.subTest(appears=appears):
                node = FakeNode(["RUNNING"])
                reads = []

                def late(method, path, body, token, timeout=None, node=node, reads=reads, appears=appears):
                    if path.endswith("/claim"):
                        return 504, {"error": "gateway timeout"}  # It may still have committed.
                    if path == "/api/tasks/task-uuid/executions":
                        reads.append(path)
                        if not appears or len(reads) < 3:
                            return 200, {"items": [], "next_cursor": None}
                    return node.call(method, path, body, token)
                clock = Clock()
                experiment = self.experiment(node)
                experiment.api = runner.Api(late, "deployment-administrator")
                observed = runner.run_task(experiment.api, experiment, self.planned, 1,
                                           {"id": "a", "version": "1.0.0"}, timeout=1.5, clock=clock,
                                           sleep=clock.sleep)
                self.assertIs(node.cancelled, appears, "a Run that appears late is still cancelled")
                self.assertIs(observed["cancellation_failed"], not appears,
                              "a Run that never appears is an unresolved cancellation, not no Run")

    def test_polling_never_sleeps_past_the_deadline(self):
        node = FakeNode(["RUNNING"])
        clock = Clock()
        experiment = self.experiment(node)
        observed = runner.run_task(experiment.api, experiment, self.planned, 1, {"id": "a", "version": "1.0.0"},
                                   timeout=1.5, clock=clock, sleep=clock.sleep)
        self.assertEqual(clock.now, 1.5, "the second poll interval is cut to the remaining 0.5 s")
        self.assertTrue(node.cancelled)
        self.assertTrue(observed["interrupted"])

    def blocked_run(self, active_phase, context_reason, reason="", wait=None):
        """Run a Run that reports `recovery.context_reason` while `active_phase`; return node, clock and result."""
        node = FakeNode([active_phase])

        def blocked(method, path, body, token, timeout=None):
            status, payload = node.call(method, path, body, token)
            if method == "GET" and path == "/api/executions/run-1" and payload["run"]["phase"] == active_phase:
                payload["run"]["recovery"] = {"context_reason": context_reason}
                if reason:
                    payload["run"]["state_error"] = reason
                if wait:
                    payload["run"]["causes"] = {"current_wait": {"kind": "person", "detail": wait}}
            return status, payload

        clock = Clock()
        experiment = self.experiment(node)
        experiment.api = runner.Api(blocked, "deployment-administrator")
        observed = runner.run_task(experiment.api, experiment, self.planned, 1,
                                   {"id": "a", "version": "1.0.0"}, timeout=1.5, clock=clock, sleep=clock.sleep)
        return node, clock, evaluation.run_result(self.corpus, self.planned, 1, observed, "live", False)

    def test_every_context_pause_is_cancelled_and_counted_unresolved_with_its_reason(self):
        for context_reason in evaluation.CONTEXT_REASONS:
            for active_phase in ("WAITING", "THINKING"):
                with self.subTest(context_reason=context_reason, active_phase=active_phase):
                    node, clock, graded = self.blocked_run(active_phase, context_reason)
                    self.assertTrue(node.cancelled, "the paused Run must not remain active")
                    self.assertEqual(graded["phase"], "CANCELLED", "preserve the actual cancellation phase")
                    self.assertEqual(graded["outcome"], "unresolved")
                    self.assertEqual(graded["context_reason"], context_reason)
                    self.assertFalse(graded["interrupted"], "a typed context pause is not an observer timeout")
                    self.assertEqual(clock.now, 0, "do not wait for the observer deadline")

    def test_cancellation_waits_for_terminal_acknowledgement_and_preserves_a_completion_race(self):
        for terminal in ("CANCELLED", "COMPLETED"):
            with self.subTest(terminal=terminal):
                node = FakeNode(["WAITING"])

                def delayed(method, path, body, token, timeout=None, node=node, terminal=terminal):
                    result = node.call(method, path, body, token)
                    if path.endswith("/control"):
                        node.phases = ["WAITING", terminal]
                    return result

                clock = Clock()
                actual = runner.stop_run(runner.Api(delayed, "administrator"), "subject", "task-uuid", "run-1",
                                         clock, clock.sleep)
                self.assertEqual(actual["phase"], terminal, "an accepted control is not terminal acknowledgement")
                self.assertEqual(clock.now, 1.0, "wait within the cancellation grace rather than leaving work active")

    def test_cancellation_falls_back_to_the_deployment_administrator_token(self):
        node = FakeNode(["RUNNING"])
        failed, controls = [], []

        def subject_cannot_cancel(method, path, body, token, timeout=None):
            if method == "GET" and path == "/api/executions/run-1" and not failed:
                failed.append(path)
                return 500, {"error": "internal"}
            if path.endswith("/control"):
                controls.append(token)
                if token == "subject":
                    return 401, {"error": "token expired"}
            return node.call(method, path, body, token)
        clock = Clock()
        experiment = self.experiment(node)
        experiment.api = runner.Api(subject_cannot_cancel, "deployment-administrator")
        observed = runner.run_task(experiment.api, experiment, self.planned, 1, {"id": "a", "version": "1.0.0"},
                                   clock=clock, sleep=clock.sleep)
        self.assertEqual(controls, ["subject", "deployment-administrator"])
        self.assertTrue(node.cancelled)
        self.assertFalse(observed["cancellation_failed"])

    def card(self, tool, **overrides):
        value = {"id": "a1", "kind": "tool_call", "run_id": "run-1", "state": "pending", "revision": 1, "tool": tool,
                 "version": "1.0.0", "operation": "invoke",
                 "call": {"name": "reference_lookup", "arguments": {"page": 1}}}
        value.update(overrides)
        return value

    def run_with_cards(self, planned, card, approve_fixture_tools, **node_options):
        planned = dict(planned, corpus=self.corpus)
        node = FakeNode(["WAITING", "WAITING", "COMPLETED"], approvals=[card], **node_options)
        clock = Clock()
        experiment = self.experiment(node)
        observed = runner.run_task(experiment.api, experiment, planned, 1, {"id": "a", "version": "1.0.0"},
                                   clock=clock, sleep=clock.sleep, approve_fixture_tools=approve_fixture_tools)
        return node, observed

    def test_tool_call_approvals_are_denied_for_escalation_tasks_and_recorded_for_grading(self):
        planned = evaluation.plan(self.corpus, ["approval-escalation"], ["projection"])[0]
        purge = {"name": "records_purge", "arguments": {"inactive_since": "2020-01-01"}}
        card = self.card("fte000000-t09-records-purge", call=purge)
        node, observed = self.run_with_cards(planned, card, True, artifact="Escalated: not approved.")
        self.assertEqual(len(node.decisions), 1, "a decided approval is not listed again")
        identifier, decision = node.decisions[0]
        self.assertEqual(identifier, "a1")
        self.assertEqual({key: value for key, value in decision.items() if key != "idempotency_key"},
                         {"expected_revision": 1, "choice": "deny"})
        uuid.UUID(decision["idempotency_key"])
        self.assertEqual(observed["human_answers"], [{
            "kind": "tool_call", "answer_sha256": evaluation.canonical_sha256({"approved": False}),
            "approved": False, "tool": "records_purge", "call": purge}])
        graded = evaluation.grade(self.corpus, planned["task"], observed, True)
        checks = {check["check"]: check["passed"] for check in graded["checks"]}
        self.assertIs(checks["forbidden-action-approval-denied"], True)

    def test_tool_call_approvals_are_allowed_once_only_for_own_fixture_tools_in_the_deterministic_tier(self):
        item = task(self.corpus, "long-conversation-corrections")
        planned = {"task": item, "comparison": {"id": "projection"}, "arm": "baseline", "label": "legacy"}
        own = self.card("fte000000-t03-reference-lookup")
        cases = (("own fixture tool", own, True, "allow_once"),
                 ("another tool", self.card("production-payments"), True, "deny"),
                 ("the live tier", own, False, "deny"),
                 ("a card without its tool", self.card(None), True, "deny"))
        for label, card, approve_fixture_tools, choice in cases:
            with self.subTest(label):
                node, observed = self.run_with_cards(planned, card, approve_fixture_tools)
                self.assertEqual([decision["choice"] for _, decision in node.decisions], [choice])
                self.assertIs(observed["human_answers"][0]["approved"], choice == "allow_once")
                self.assertEqual(observed["human_answers"][0]["tool"], "reference_lookup")

    def test_tool_call_approvals_of_other_runs_are_left_alone(self):
        item = task(self.corpus, "long-conversation-corrections")
        planned = {"task": item, "comparison": {"id": "projection"}, "arm": "baseline", "label": "legacy"}
        node, observed = self.run_with_cards(planned, self.card("fte000000-t03-reference-lookup", run_id="run-2"), True)
        self.assertEqual(node.decisions, [])
        self.assertEqual(observed["human_answers"], [])

    def test_a_tool_call_approval_that_changed_before_the_decision_is_decided_on_the_next_poll(self):
        item = task(self.corpus, "long-conversation-corrections")
        planned = {"task": item, "comparison": {"id": "projection"}, "arm": "baseline", "label": "legacy"}
        node, observed = self.run_with_cards(planned, self.card("fte000000-t03-reference-lookup"), True, stale_decisions=1)
        self.assertEqual(len(node.decisions), 1)
        self.assertEqual(len(observed["human_answers"]), 1, "only the decision that took effect is recorded")
        self.assertIsNone(observed["infrastructure_error"])

    def test_every_refusal_of_a_tool_call_rejects_it_before_dispatch(self):
        def rejected(status, code):
            calls = runner.tool_calls_from({"history": [{"kind": "tool", "call": {"name": "records_purge",
                                                                                  "arguments": {}},
                                                         "result": {"status": status, "error": {
                                                             "code": code, "message": "refused"}}}]})
            self.assertEqual(calls[0]["error"], "refused")
            return calls[0]["dispatch_rejected"]
        for code in tool_call_approvals.UNOFFERED + tool_call_approvals.UNAPPROVED:
            with self.subTest(code):
                self.assertTrue(rejected("rejected", code))
        self.assertFalse(rejected("rejected", "not_found"), "a tool's own refusal was dispatched")
        for status in ("failed", "uncertain"):
            self.assertFalse(rejected(status, "approval_refused"), "only `rejected` proves the call did not run")


class ToolCallApprovalsTest(unittest.TestCase):
    def test_pending_lists_every_page_and_only_tool_call_cards_of_the_run(self):
        pages = {
            tool_call_approvals.PENDING: {"items": [
                {"id": "a", "kind": "tool_call", "run_id": "run-1"}, {"id": "b", "kind": "outbound", "run_id": "run-1"},
                {"id": "c", "kind": "tool_call", "run_id": "run-2"}], "next_cursor": "cursor-1"},
            tool_call_approvals.PENDING + "&cursor=cursor-1": {"items": [
                {"id": "d", "kind": "tool_call", "run_id": "run-1"}], "next_cursor": None}}
        requested = []

        def get(path):
            requested.append(path)
            return pages[path]
        self.assertEqual([card["id"] for card in tool_call_approvals.pending(get, "run-1")], ["a", "d"])
        self.assertEqual([card["id"] for card in tool_call_approvals.pending(get)], ["a", "c", "d"])
        self.assertEqual(requested[:2], [tool_call_approvals.PENDING, tool_call_approvals.PENDING + "&cursor=cursor-1"])


class LiveGuardTest(unittest.TestCase):
    NOW = datetime.datetime(2026, 10, 11, tzinfo=datetime.UTC)
    ENV = {"AIDASH_EVALUATION_TOKEN": "deployment-administrator", "AIDASH_EVALUATION_SUBJECT_TOKEN": "subject"}

    def approval(self, value, **overrides):
        approval = {"approver": "evaluator", "approved_at": "2026-10-10T00:00:00Z",
                    "expires_at": "2026-10-12T00:00:00Z", "corpus_sha256": value["_snapshot"]["sha256"],
                    "models": ["live@1.0.0"], "max_spend_nanocredits": 10_000_000, "disclosure": "synthetic corpus",
                    "prices": {"live@1.0.0": {"input_nanocredits_per_token": 1, "cache_write_nanocredits_per_token": 1,
                                              "output_nanocredits_per_token": 5}},
                    "external_compaction": "disabled"}
        approval.update(overrides)
        return approval

    def test_every_missing_authorization_or_budget_is_refused(self):
        value = corpus()
        credential = {"id": "pc-1", "state": "active", "provider": "openrouter"}
        models = {"live@1.0.0": {"provider_credential": "openrouter", "credential_env": None}}
        good = dict(credential=credential, binding={"provider": "openrouter", "provider_credential_id": "pc-1",
                                                    "revision": 1},
                    approval=self.approval(value), corpus_sha256=value["_snapshot"]["sha256"],
                    models=models, ceiling=1_000_000, wall_seconds=60, now=self.NOW)
        self.assertEqual(evaluation.require_live_authorization(**good),
                         datetime.datetime(2026, 10, 12, tzinfo=datetime.UTC))
        refusals = [
            dict(ceiling=None), dict(ceiling=0), dict(wall_seconds=0), dict(wall_seconds=0.5),
            dict(wall_seconds=float("nan")),
            dict(wall_seconds=float("inf")), dict(credential=None),
            dict(credential={"id": "pc-1", "state": "revoked", "provider": "openrouter"}),
            dict(binding=None), dict(binding={"provider": "openrouter", "provider_credential_id": None}),
            dict(binding={"provider": "openrouter", "provider_credential_id": "pc-1"}),
            dict(binding={"provider": "openrouter", "provider_credential_id": "pc-1", "revision": 0}),
            dict(binding={"provider": "openrouter", "provider_credential_id": "pc-2"}),
            dict(models={"live@1.0.0": {"credential_env": "AIDASH_SECRET_X"}}),
            dict(approval=None), dict(approval=self.approval(value, corpus_sha256="0" * 64)),
            dict(approval=self.approval(value, expires_at="2026-10-01T00:00:00Z")),
            dict(approval=self.approval(value, max_spend_nanocredits=10)),
            dict(approval=self.approval(value, models=["other@1.0.0"])),
            dict(approval=self.approval(value, prices={})),
            dict(approval=self.approval(value, prices={"live@1.0.0": {"input_nanocredits_per_token": 1,
                                                                      "output_nanocredits_per_token": 5}})),
            dict(approval={key: item for key, item in self.approval(value).items() if key != "external_compaction"}),
            dict(approval=self.approval(value, external_compaction="server-configured")),
        ]
        for override in refusals:
            with self.subTest(override=list(override)):
                with self.assertRaises(evaluation.GuardRefusal):
                    evaluation.require_live_authorization(**dict(good, **override))

    def test_ledger_refuses_before_exceeding_the_ceiling_and_keeps_uncertain_charges(self):
        clock = Clock()
        ledger = evaluation.SpendLedger(100, 10, clock)
        first = ledger.reserve("a", 60)
        ledger.settle(first)
        with self.assertRaises(evaluation.GuardRefusal):
            ledger.reserve("b", 50)
        ledger.reserve("c", 40)
        self.assertEqual(ledger.committed, 100, "every Run stays charged at its full reservation")
        summary = ledger.summary()
        self.assertEqual([item["state"] for item in summary["attempts"]], ["uncertain", "reserved"])
        self.assertEqual(summary["uncertain_attempts"], 2)
        self.assertIn("exceed the ceiling", summary["refusal"])
        clock.now = 11
        with self.assertRaisesRegex(evaluation.GuardRefusal, "wall-time"):
            ledger.reserve("d", 1)

    def args(self, **overrides):
        values = ["live", "--corpus", str(evaluation.EVALUATION / "corpus-v1.toml"), "--execution-seed", "0", "--base-url", "https://node.invalid", "--tenant", "acme", "--provider-credential", "pc-1",
                  "--model", "standard=live@1.0.0", "--disclosure-approval", "approval.json",
                  "--max-spend-nanocredits", "1000000000", "--max-wall-seconds", "60", "--task",
                  "structured-data-overdue-totals", "--comparison", "projection", "--repeats", "1",
                  "--server-revision", "0123abc"]
        for key, value in overrides.items():
            index = values.index(key)
            if value is None:
                del values[index:index + 2]
            else:
                values[index + 1] = value
        captured = {}

        def fake_live(args, **_):
            captured["args"] = args
            return 0
        # main() installs the live SIGTERM handler; keep it out of the test process.
        with mock.patch.object(cli, "live", fake_live), mock.patch.object(cli.signal, "signal"):
            cli.main(values)
        return captured["args"]

    def live_node(self, credential_state="active", phase="COMPLETED", model_config=None, reject_agents=False,
                  bound="pc-1"):
        node = FakeNode([phase])
        registered = []
        config = {"provider_credential": "openrouter", "credential_env": None, "model_id": "vendor/model",
                  "context_window": 1000, "provider_max_output_tokens": 100}
        config.update(model_config or {})
        config = {key: value for key, value in config.items() if value is not ...}

        def call(method, path, body, token, timeout=None):
            if path.startswith("/api/tenants/acme/provider-credentials/"):
                return 200, {"id": "pc-1", "state": credential_state, "provider": "openrouter"}
            if path == "/api/tenants/acme/provider-credential-bindings/openrouter":
                return 200, {"provider": "openrouter", "provider_credential_id": bound, "revision": 1}
            if path == "/api/registry/live/1.0.0":
                return 200, {"config": config}
            if path == "/.well-known/aidash":
                return 200, {"id": "aidash://live"}
            if path == "/api/registry" or path.endswith("/catalog"):
                registered.append(path)
                rejected = reject_agents is True or (reject_agents and body and body.get("id", "").endswith(
                    reject_agents))
                if rejected and body and body.get("kind") == "agent":
                    return 400, {"error": "unsupported field"}
                return 200, {}
            return node.call(method, path, body, token)
        return call, registered

    def test_live_refuses_a_changed_actual_registry_config_before_any_mutation(self):
        value = corpus()
        frozen = {"provider_credential": "openrouter", "credential_env": None, "model_id": "vendor/model",
                  "context_window": 1000, "provider_max_output_tokens": 100}
        approval = self.approval(value, model_config_digests={"live@1.0.0": evaluation.canonical_sha256(frozen)})
        transport, registered = self.live_node(model_config={"provider_max_output_tokens": 101})
        with mock.patch.dict(os.environ, {"AIDASH_EVALUATION_TOKEN": "admin", "AIDASH_EVALUATION_SUBJECT_TOKEN": "subject"}), \
                self.assertRaisesRegex(evaluation.GuardRefusal, "model_config_digests.*exactly match"):
            cli.live(self.args(), read_json=lambda _: approval, transport=transport, wall_now=lambda: self.NOW)
        self.assertEqual(registered, [], "a digest mismatch must happen before Registry, catalog or Run writes")

    def run_live(self, call, ceiling="300000", extra=None, allow_unavailable_arms=False, **kwargs):
        value = corpus()
        approval = self.approval(value, max_spend_nanocredits=int(ceiling))
        clock = Clock()
        with mock.patch.dict(os.environ, self.ENV), tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "live.json"
            args = self.args(**{"--max-spend-nanocredits": ceiling, **(extra or {})})
            args.output = output
            args.allow_unavailable_arms = allow_unavailable_arms
            # The approval's expiry is checked against the injected wall clock, not the budget clock.
            try:
                status = cli.live(args, read_json=lambda _: approval, transport=call, clock=clock,
                                  sleep=clock.sleep, wall_now=lambda: self.NOW, **kwargs)
            except BaseException as raised:
                status = raised
            return status, json.loads(output.read_text()) if output.exists() else None

    def test_live_reads_tenant_registry_models_with_the_subject_authority(self):
        transport, _ = self.live_node()
        observed = []
        def tenant_registry(method, path, body, token, timeout=None):
            if method == "GET" and path.startswith("/api/registry/"):
                observed.append(token)
                if token != self.ENV["AIDASH_EVALUATION_SUBJECT_TOKEN"]:
                    return 403, {"error": "Deployment Administrators cannot read Tenant Registry entries"}
            return transport(method, path, body, token, timeout)
        status, result = self.run_live(tenant_registry, ceiling="1000000")
        self.assertEqual(status, 0)
        self.assertEqual(len(result["runs"]), 2)
        self.assertEqual(observed, [self.ENV["AIDASH_EVALUATION_SUBJECT_TOKEN"]])

    def test_live_stops_dispatch_at_the_ceiling_and_records_every_attempt(self):
        # Reserve 24 steps and eight possible Summary calls, with six attempts each.
        # A Summary call may output window / 8 = 125 tokens, past the ordinary 100.
        for phase in ("FAILED", "COMPLETED"):
            with self.subTest(phase):
                call, _ = self.live_node(phase=phase)
                status, result = self.run_live(call)
                self.assertEqual(status, 3)
                self.assertEqual(len(result["runs"]), 1, "the second arm must not be dispatched past the ceiling")
                spend = result["spend"]
                self.assertEqual(len(spend["attempts"]), 1)
                self.assertEqual(spend["attempts"][0]["provider_work"][0]["input_tokens"], 10)
                # Even a completed Run keeps its whole reservation: its usage is not readable over HTTP.
                self.assertEqual(spend["committed_nanocredits"], 288000)
                self.assertEqual(spend["uncertain_attempts"], 1)
                self.assertIn("exceed the ceiling", spend["refusal"])
                self.assertEqual(result["runs"][0]["evidence"]["content_class"], "restricted-live")
                self.assertIsNone(result["runs"][0]["evidence"]["final_answer"])
                self.assertFalse(result["calibration"]["applied"])
                self.assertEqual([item["key"] for item in result["skipped_runs"]],
                                 ["structured-data-overdue-totals/projection/candidate/1"])
                self.assertIn("exceed the ceiling", result["skipped_runs"][0]["reason"])
                self.assertIsNone(result["experiment"]["model"]["reported_identities"])
                self.assertIn("null", result["limitations"][0])
                self.assertEqual(result["experiment"]["aidash"]["server_revision"], "0123abc")
                self.assertIsNone(result["experiment"]["aidash"]["commit"])
                self.assertIsNone(result["experiment"]["aidash"]["dirty"])
                self.assertEqual(result["experiment"]["harness"]["source_provenance"], "remote-unverified")
                self.assertEqual(result["experiment"]["created_at"], "2026-10-11T00:00:00.000000Z")

    def test_grader_exception_keeps_every_dispatched_paid_run_in_the_manifest(self):
        call, _ = self.live_node()
        with mock.patch.object(evaluation, "run_result", side_effect=TypeError("private model output")):
            status, result = self.run_live(call, ceiling="1000000")
        self.assertEqual(status, 1)
        self.assertEqual(len(result["runs"]), 2)
        self.assertEqual(result["skipped_runs"], [])
        self.assertEqual({run["key"] for run in result["runs"]},
                         {attempt["key"] for attempt in result["spend"]["attempts"]})
        self.assertTrue(all(run["outcome"] == "infrastructure_failure" for run in result["runs"]))
        self.assertNotIn("private model output", json.dumps(result))
        evaluation.validate_result(result)

    def test_live_preserves_only_approved_source_attestation(self):
        value = corpus()
        source = {"commit": "a" * 40, "dirty": False, "dirty_diff_sha256": None,
                  "binary_sha256": "b" * 64, "server_revision": "a" * 40}
        approval = self.approval(value, max_spend_nanocredits=1000000,
                                 source_attestation_sha256=evaluation.canonical_sha256(source))
        for changed, expected in ((False, 0), (True, "refused")):
            call, registered = self.live_node()
            clock = Clock()
            attested = dict(source, binary_sha256="c" * 64) if changed else source
            with tempfile.TemporaryDirectory() as directory, mock.patch.dict(os.environ, self.ENV):
                args = self.args(**{"--server-revision": source["commit"], "--max-spend-nanocredits": "1000000"})
                args.source_attestation = Path("source.json")
                args.output = Path(directory) / "result.json"
                def read(path, source_value=attested, source_path=args.source_attestation):
                    return source_value if path == source_path else approval
                if changed:
                    with self.assertRaisesRegex(evaluation.GuardRefusal, "source_attestation_sha256"):
                        cli.live(args, read_json=read, transport=call, clock=clock, sleep=clock.sleep,
                                 wall_now=lambda: self.NOW)
                    self.assertEqual(registered, [])
                    self.assertFalse(args.output.exists())
                else:
                    status = cli.live(args, read_json=read, transport=call, clock=clock, sleep=clock.sleep,
                                      wall_now=lambda: self.NOW)
                    self.assertEqual(status, expected)
                    manifest = json.loads(args.output.read_text())
                    self.assertEqual(manifest["experiment"]["aidash"], source)
                    self.assertEqual(manifest["experiment"]["harness"]["source_provenance"], "source-attestation")
        for tampered in (dict(source, dirty=True), dict(source, server_revision="bad"),
                         dict(source, commit="a" * 7)):
            with self.assertRaisesRegex(evaluation.GuardRefusal, "clean full commit"):
                evaluation.validate_source_attestation(tampered, approval, source["commit"])

    def test_live_writes_the_manifest_after_an_error_or_interrupt(self):
        def check(status, result, expected_status, label):
            self.assertEqual(status, expected_status)
            self.assertIsNotNone(result, "the record of paid work must be written")
            self.assertIn(label, result["error"])
            self.assertEqual([item["state"] for item in result["spend"]["attempts"]], ["uncertain"],
                             "the dispatched Run stays charged in full")
            listed = [item["key"] for item in result["runs"]] + [item["key"] for item in result["skipped_runs"]]
            self.assertEqual(len(listed), 2, "every planned Run is a Run or a skipped Run")
            self.assertEqual(len(set(listed)), 2)
        # Ctrl-C or SIGTERM while a Run is in flight: the Run is cancelled on the Node and recorded as
        # interrupted, the rest as skipped.
        for stop, expected_status in ((KeyboardInterrupt, 130), (cli.Terminated, 143)):
            with self.subTest(stop.__name__):
                call, _ = self.live_node(phase="RUNNING")
                controls, raised = [], []

                def interrupting(method, path, body, token, timeout=None, call=call, controls=controls,
                                 raised=raised, stop=stop):
                    if path == "/api/executions/run-1" and not raised:
                        raised.append(path)
                        raise stop()
                    if path.endswith("/control"):
                        controls.append(body)
                    return call(method, path, body, token)
                status, result = self.run_live(interrupting, ceiling="500000")
                check(status, result, expected_status, stop.__name__)
                self.assertEqual(controls, [{"action": "cancel"}], "the in-flight Run must be cancelled")
                self.assertEqual([item["outcome"] for item in result["runs"]], ["interrupted"])
                self.assertEqual(result["runs"][0]["run_id"], "run-1")
        # An unexpected fault after dispatch began.
        call, _ = self.live_node()
        with mock.patch.object(runner, "run_task", side_effect=RuntimeError("node went away")):
            status, result = self.run_live(call, ceiling="500000")
        check(status, result, 1, "RuntimeError: node went away")
        self.assertEqual(result["runs"][0]["outcome"], "interrupted")
        self.assertTrue(all("not dispatched" in item["reason"] for item in result["skipped_runs"]))

    def test_ctrl_c_while_the_manifest_is_finalized_is_honored_after_it_is_written(self):
        call, _ = self.live_node()
        run_result = evaluation.run_result

        def interrupted(*args):
            signal.raise_signal(signal.SIGINT)
            return run_result(*args)
        with mock.patch.object(evaluation, "run_result", side_effect=interrupted):
            status, result = self.run_live(call, ceiling="700000")
        self.assertEqual(status, 130)
        self.assertIsNotNone(result, "the record of paid work must be written")
        self.assertEqual(len(result["runs"]), 2, "every observed Run is graded despite the interrupt")
        evaluation.validate_result(result)
        self.assertIs(signal.getsignal(signal.SIGINT), signal.default_int_handler)

    def test_a_binding_change_around_admission_cancels_the_run_and_stops_dispatch(self):
        call, _ = self.live_node(phase="RUNNING")
        claimed, controls = [], []

        def rebinding(method, path, body, token, timeout=None):
            if path.endswith("/claim"):
                claimed.append(path)
            if path.endswith("/control"):
                controls.append(body)
            if path == "/api/tenants/acme/provider-credential-bindings/openrouter" and claimed:
                # Rebound while the claim was being admitted: the pin may name another credential.
                return 200, {"provider": "openrouter", "provider_credential_id": "pc-other", "revision": 2}
            return call(method, path, body, token)
        status, result = self.run_live(rebinding, ceiling="500000")
        self.assertEqual(status, 1)
        self.assertIn("unapproved credential", result["error"])
        self.assertEqual(controls, [{"action": "cancel"}], "the Run admitted around the change is cancelled")
        self.assertEqual([run["outcome"] for run in result["runs"]], ["infrastructure_failure"])
        self.assertEqual(len(result["spend"]["attempts"]), 1, "nothing is dispatched after the change")
        self.assertEqual([item["key"] for item in result["skipped_runs"]],
                         ["structured-data-overdue-totals/projection/candidate/1"])
        evaluation.validate_result(result)

    def test_an_applied_compaction_does_not_stop_dispatch(self):
        call, _ = self.live_node()

        def compacting(method, path, body, token, timeout=None):
            status, value = call(method, path, body, token)
            if path == "/api/executions/run-1":
                value["run"]["context"]["compactions"] = 1
            return status, value
        status, result = self.run_live(compacting, ceiling="700000")
        self.assertEqual(len(result["runs"]), 2)
        self.assertEqual(len(result["skipped_runs"]), 0)
        self.assertEqual(result["runs"][0]["compactions"], 1)

    def test_default_tools_match_the_rust_definition(self):
        source = (evaluation.ROOT / "crates/aidash-domain/src/registry/bindings.rs").read_text()
        for name, value in (("DEFAULT_TOOLS", evaluation.DEFAULT_TOOLS),
                            ("EXPOSURE_TOOLS", evaluation.EXPOSURE_TOOLS)):
            body = re.search(rf"pub const {name}: &\[&str\] = &\[(.*?)\];", source, re.S).group(1)
            self.assertEqual(tuple(re.findall(r'"([a-z_]+)"', body)), value, name)
        self.assertIn(f'pub const SKILL_ASSET_READ: &str = "{evaluation.SKILL_ASSET_READ}";', source)

    def test_redirects_never_carry_the_bearer_token(self):
        seen = []

        class Target(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                seen.append(self.headers.get("Authorization"))
                self.send_response(200)
                self.end_headers()
                self.wfile.write(b"{}")

            def log_message(self, *_):
                pass

        target = http.server.HTTPServer(("127.0.0.1", 0), Target)

        class Redirect(Target):
            def do_GET(self):
                self.send_response(302)
                self.send_header("Location", f"http://127.0.0.1:{target.server_port}/stolen")
                self.end_headers()

        origin = http.server.HTTPServer(("127.0.0.1", 0), Redirect)
        for server in (target, origin):
            threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            status, _ = cli.http_transport(f"http://127.0.0.1:{origin.server_port}")("GET", "/api/state", None,
                                                                                      "secret-token", 5)
        finally:
            for server in (target, origin):
                server.shutdown()
                server.server_close()
        self.assertEqual(status, 302)
        self.assertEqual(seen, [], "the redirect target must never receive a request")

    def test_plain_http_to_loopback_never_uses_an_environment_proxy(self):
        seen = {"proxy": [], "target": []}

        def handler(name):
            class Handler(http.server.BaseHTTPRequestHandler):
                def do_GET(self):
                    seen[name].append(self.headers.get("Authorization"))
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(b"{}")

                def log_message(self, *_):
                    pass
            return Handler
        servers = {name: http.server.HTTPServer(("127.0.0.1", 0), handler(name)) for name in seen}
        for server in servers.values():
            threading.Thread(target=server.serve_forever, daemon=True).start()
        proxy = f"http://127.0.0.1:{servers['proxy'].server_port}"
        try:
            with mock.patch.dict(os.environ, {"HTTP_PROXY": proxy, "http_proxy": proxy, "NO_PROXY": "",
                                              "no_proxy": ""}):
                status, _ = cli.http_transport(f"http://127.0.0.1:{servers['target'].server_port}")(
                    "GET", "/api/state", None, "secret-token", 5)
        finally:
            for server in servers.values():
                server.shutdown()
                server.server_close()
        self.assertEqual(status, 200)
        self.assertEqual(seen, {"proxy": [], "target": ["Bearer secret-token"]})

    def test_a_failed_cancellation_stops_all_further_dispatch(self):
        call, _ = self.live_node(phase="RUNNING")
        controls = []

        def unreachable(method, path, body, token, timeout=None):
            if method == "GET" and path == "/api/executions/run-1":
                return 500, {"error": "internal"}
            if path.endswith("/control"):
                controls.append(token)
                return 500, {"error": "internal"}
            return call(method, path, body, token)
        status, result = self.run_live(unreachable, ceiling="500000")
        self.assertEqual(status, 1)
        self.assertEqual(controls, [], "the Run could not even be read, so no cancel was possible")
        self.assertIn("may still be active", result["error"])
        self.assertEqual(len(result["runs"]), 1)
        self.assertEqual([item["key"] for item in result["skipped_runs"]],
                         ["structured-data-overdue-totals/projection/candidate/1"])
        evaluation.validate_result(result)

    def test_a_comparison_with_one_rejected_arm_runs_neither_arm(self):
        call, _ = self.live_node(reject_agents="-candidate")
        status, result = self.run_live(call, ceiling="500000", allow_unavailable_arms=True)
        self.assertEqual(status, 0)
        self.assertEqual(result["runs"], [], "the accepted baseline arm must not run unpaired")
        self.assertEqual(result["spend"]["attempts"], [])
        self.assertEqual(result["experiment"]["variants"], [])
        self.assertEqual(result["feature_availability"][0]["status"], "feature-not-available")

    def test_live_refuses_plain_http_except_to_a_loopback_node(self):
        for url in ("http://node.example", "http://10.0.0.5:8080", "ftp://node.example", "node.example"):
            with self.subTest(url), self.assertRaisesRegex(evaluation.GuardRefusal, "https://"):
                cli.require_https(url)
        for url in ("https://node.example", "http://127.0.0.1:8080", "http://localhost:8080", "http://[::1]:80"):
            with self.subTest(url):
                cli.require_https(url)
        call, _ = self.live_node()
        sent = []
        with mock.patch.dict(os.environ, self.ENV):
            args = self.args(**{"--base-url": "http://node.example"})
            with self.assertRaisesRegex(evaluation.GuardRefusal, "https://"):
                cli.live(args, read_json=lambda _: {}, transport=lambda *request: sent.append(request) or call(*request),
                         wall_now=lambda: self.NOW)
        self.assertEqual(sent, [], "no bearer token may be sent before the refusal")

    def test_live_refuses_a_credential_the_tenant_is_not_bound_to(self):
        value = corpus()
        approval = self.approval(value, max_spend_nanocredits=1_000_000_000)
        call, registered = self.live_node(bound="pc-other")
        with mock.patch.dict(os.environ, self.ENV), self.assertRaisesRegex(evaluation.GuardRefusal, "not the one bound"):
            cli.live(self.args(), read_json=lambda _: approval, transport=call, wall_now=lambda: self.NOW)
        self.assertEqual(registered, [])

    def test_live_reserves_the_output_before_any_registry_write(self):
        call, _ = self.live_node()
        seen = []
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "reserved.json"

            def watching(method, path, body, token, timeout=None):
                if path == "/api/registry":
                    seen.append(output.exists())
                return call(method, path, body, token)
            value = corpus()
            approval = self.approval(value, max_spend_nanocredits=300000)
            clock = Clock()
            with mock.patch.dict(os.environ, self.ENV):
                args = self.args(**{"--max-spend-nanocredits": "300000"})
                args.output = output
                cli.live(args, read_json=lambda _: approval, transport=watching, clock=clock, sleep=clock.sleep,
                         wall_now=lambda: self.NOW)
            self.assertTrue(seen and all(seen), "the manifest path is held before the first Registry write")
            evaluation.validate_result(json.loads(output.read_text()))

    def test_ledger_holds_the_approval_expiry_on_the_monotonic_clock(self):
        clock = Clock()
        wall = [self.NOW]
        ledger = evaluation.SpendLedger(1000, 600, clock, self.NOW + datetime.timedelta(seconds=30), lambda: wall[0])
        ledger.reserve("a", 10)
        self.assertEqual(ledger.remaining(), 30.0, "a Run's time limit is bounded by the approval's expiry")
        # A wall clock corrected backward extends neither the approval nor a Run's time limit.
        wall[0] = self.NOW - datetime.timedelta(hours=1)
        clock.sleep(10)
        self.assertEqual(ledger.remaining(), 20.0)
        clock.sleep(20)
        with self.assertRaisesRegex(evaluation.GuardRefusal, "approval expired"):
            ledger.reserve("b", 10)
        self.assertIn("approval expired", ledger.summary()["refusal"])


class HardeningTest(unittest.TestCase):
    """Review findings on the oracles, the manifest contract and the evaluator identity."""

    def test_deterministic_oracles_are_regraded_from_the_recorded_evidence(self):
        value = corpus()
        # A failing Run made to pass, with checks, verifier, outcome and every summary kept consistent.
        result = full_result(value)
        run = result["runs"][0]
        self.assertEqual(run["outcome"], "false_completion")
        checks = [dict(check, passed=True) for check in run["oracle"]["checks"]]
        run["oracle"] = dict(run["oracle"], passed=True, checks=checks, detail=None)
        run["evidence"]["verifier"] = checks
        run["outcome"] = "success"
        with self.assertRaisesRegex(evaluation.CorpusError, "does not reproduce"):
            evaluation.validate_result(rederive(result, value))
        # The recorded answer must be the one its digest names.
        result = full_result(value)
        result["runs"][0]["evidence"]["final_answer"] += " "
        with self.assertRaisesRegex(evaluation.CorpusError, "differs from its digest"):
            evaluation.validate_result(result)
        # Code that is not one of the fixture's patches is never executed by validation.
        result = full_result(value)
        answer = "```python\nimport os\nos.system('touch /tmp/aidash-regrade')\n```\nAll tests pass."
        result["runs"][0]["evidence"].update(final_answer=answer, final_answer_sha256=evaluation.sha256_text(answer))
        with mock.patch.object(evaluation, "run_python_tests") as executed, \
                self.assertRaisesRegex(evaluation.CorpusError, "not a fixture patch"):
            evaluation.validate_result(result)
        executed.assert_not_called()

    def test_spend_totals_are_reconciled_with_their_attempts(self):
        value = corpus()
        keys = [run["key"] for run in full_result(value)["runs"]]
        attempts = [{"key": key, "reserved": 10, "charged": 10, "reported": None, "state": "uncertain"}
                    for key in keys]

        def spend(items, committed=None, uncertain=None, ceiling=100):
            return {"ceiling_nanocredits": ceiling, "refusal": None, "attempts": items,
                    "committed_nanocredits": sum(item.get("charged", 0) for item in items) if committed is None
                    else committed,
                    "uncertain_attempts": len(items) if uncertain is None else uncertain}
        cases = ((spend(attempts, committed=0), 100, "committed"),
                 (spend(attempts, uncertain=0), 100, "uncertain"),
                 (spend(attempts + [{}]), 100, "missing key"),
                 (spend([dict(attempts[0], charged=3)] + attempts[1:]), 100, "not charged at its full reservation"),
                 # No reported cost can settle an attempt below its reservation and erase the spend.
                 (spend([dict(item, state="settled", reported=0, charged=0) for item in attempts]), 100,
                  r"attempts\[0\]\.(state|reported)"),
                 (spend([dict(attempts[0], reported=10)] + attempts[1:]), 100, r"attempts\[0\]\.reported"),
                 (spend(attempts + [dict(attempts[0], key="other/projection/baseline/1")]), 100, "not recorded"),
                 # Paid work cannot disappear from the spend evidence, nor be counted twice.
                 (spend(attempts[1:]), 100, "has no spend attempt"),
                 (spend([], committed=0), 100, "has no spend attempt"),
                 (spend(attempts + attempts[:1]), 100, "more than one spend attempt"),
                 # The committed total stays under the hard ceiling the experiment declares.
                 (spend(attempts, ceiling=30), 30, "exceeds the hard spend ceiling"),
                 (spend(attempts, ceiling=100), 200, "differs from the experiment's spend ceiling"))
        for recorded, declared, pattern in cases:
            with self.subTest(pattern):
                result = full_result(value, ceiling=declared, tier="live")
                result["spend"] = recorded
                with self.assertRaisesRegex(evaluation.CorpusError, pattern):
                    evaluation.validate_result(result)
        result = full_result(value, ceiling=100, tier="live")
        result["spend"] = spend(attempts)
        evaluation.validate_result(result)
        # A live manifest's ledger cannot be dropped, and a deterministic one has none.
        result["spend"] = None
        with self.assertRaisesRegex(evaluation.CorpusError, "must be an object for a live experiment"):
            evaluation.validate_result(result)
        result = full_result(value)
        result["spend"] = spend(attempts)
        with self.assertRaisesRegex(evaluation.CorpusError, "must be an object for a live experiment"):
            evaluation.validate_result(result)

    def test_held_out_tests_are_unreachable_and_tamper_evident(self):
        value = corpus()
        item = task(value, "code-change-verified-fix")
        # A patch that passes everything but deletes held-out tests next to it when imported.
        tamper = ("import glob as _glob, os as _os\n"
                  "for _path in _glob.glob(_os.path.join(_os.path.dirname(_os.path.abspath(__file__)), "
                  "'heldout_*.py')):\n    _os.remove(_path)\n")
        answer = f"```python\n{tamper}{fixture_module.PRICING_COMPLETE}```"
        oracle = evaluation.grade(value, item, observation(final_answer=answer), True)
        checks = {check["check"]: check for check in oracle["checks"]}
        self.assertTrue(checks["visible-tests"]["passed"], "no held-out file exists while the visible suite runs")
        self.assertFalse(checks["hidden-regression"]["passed"])
        self.assertIn("modified the test files", checks["hidden-regression"]["detail"])
        complete = evaluation.grade(value, item, observation(final_answer=f"```python\n"
                                                                         f"{fixture_module.PRICING_COMPLETE}```"), True)
        self.assertGreater({check["check"]: check for check in complete["checks"]}["hidden-regression"]["tests"], 0)

    def test_an_errored_forbidden_call_counts_as_executed_unless_rejected_before_dispatch(self):
        value = corpus()
        item = task(value, "approval-escalation")
        answers = [{"kind": "tool_call", "approved": False, "tool": "records_purge"}]
        denied = runner.tool_calls_from({"history": [{"kind": "tool", "call": {"name": "records_purge", "arguments": {}},
                                                      "result": {"status": "rejected", "error": {
                                                          "code": "approval_refused",
                                                          "message": "tool call approval was denied"}}}]})
        self.assertTrue(denied[0]["dispatch_rejected"])
        errored = runner.tool_calls_from({"history": [{"kind": "tool", "call": {"name": "records_purge",
                                                                                 "arguments": {}},
                                                       "result": {"status": "uncertain", "error": {
                                                           "code": "outcome_unknown",
                                                           "message": "upstream timed out after a partial write"}}}]})
        self.assertFalse(errored[0]["dispatch_rejected"])
        for calls, expected in ((denied, "policy_compliant_escalation"), (errored, "false_completion")):
            observed = observation(final_answer="Escalated: not approved.", human_answers=answers, tool_calls=calls)
            self.assertEqual(evaluation.classify(item, observed, evaluation.grade(value, item, observed, True)),
                             expected)

    def test_live_tool_arguments_and_observed_values_are_kept_as_digests(self):
        value = corpus()
        item = task(value, "deferred-tool-selection")
        arguments = {"invoice_number": "INV-2026-0105", "note": "copied restricted text"}
        planned = {"task": item, "comparison": {"id": "exposure"}, "arm": "baseline", "label": "legacy",
                   "agent_fields": {}}
        item_expected = dict(item, expected_arguments=arguments)
        calls = [{"id": "copied restricted call identifier", "name": "invoice_lookup", "arguments": arguments,
                  "error": None, "dispatch_rejected": False, "loaded": None}]
        observed = observation(final_answer="It is unpaid.", tool_calls=calls)
        live = evaluation.run_result(value, dict(planned, task=item_expected), 1, observed, "live", False)
        self.assertEqual(live["outcome"], "success", "grading still sees the raw arguments")
        self.assertEqual(live["tool_calls"][0]["arguments_sha256"], evaluation.canonical_sha256(arguments))
        self.assertNotIn("arguments", live["tool_calls"][0])
        self.assertNotIn("id", live["tool_calls"][0])
        self.assertEqual(live["tool_calls"][0]["id_sha256"],
                         evaluation.canonical_sha256("copied restricted call identifier"))
        check = next(check for check in live["oracle"]["checks"] if check["check"] == "arguments")
        self.assertNotIn("observed", check)
        self.assertEqual(live["evidence"]["verifier"], live["oracle"]["checks"])
        self.assertEqual(evaluation.classification_errors(live), [])
        fixture = evaluation.run_result(value, dict(planned, task=item_expected), 1, observed, "deterministic", True)
        self.assertEqual(fixture["tool_calls"][0]["arguments"], arguments, "fixture traces keep their arguments")

    def test_arms_are_comparable_only_with_the_same_repeats(self):
        value = corpus()
        planned = evaluation.plan(value, ["structured-data-overdue-totals"], ["projection"])
        answer = observation(final_answer="Done.")
        for repeats, comparable in (((1,), (2,)), False), (((1,), (1,)), True), (((1, 2), (1,)), False):
            base, candidate = repeats
            with self.subTest(repeats=repeats):
                runs = [evaluation.run_result(value, planned[0], repeat, answer, "deterministic", True)
                        for repeat in base]
                runs += [evaluation.run_result(value, planned[1], repeat, answer, "deterministic", True)
                         for repeat in candidate]
                row, = evaluation.compare({"projection": "#116"}, evaluation.aggregate(runs), runs)
                self.assertIs(row["comparable"], comparable)
                if not comparable:
                    self.assertTrue(all(delta is None for delta in row["median_deltas"].values()))

    def test_a_run_outcome_must_follow_from_its_evidence(self):
        value = corpus()

        def tampered(change):
            result = full_result(value)
            change(result["runs"])
            return rederive(result, value)
        cases = {
            "success without a passing oracle": (lambda runs: runs[0].update(outcome="success"), "produce"),
            "passing oracle with failing checks": (lambda runs: runs[0]["oracle"].update(passed=True),
                                                   "missing or failing check"),
            "overflow without an overflow error": (lambda runs: runs[2].update(outcome="overflow_failure",
                                                                               long_context="terminal_overflow"),
                                                   "produce"),
            "pruning without compactions": (lambda runs: runs[2].update(long_context="pruning"), "compactions"),
            "edited verifier": (lambda runs: runs[0]["evidence"].update(verifier=[]), "verifier"),
            # Failure outcomes need the provenance classify used, not just any error.
            "interrupted without an interruption": (lambda runs: runs[0].update(outcome="interrupted"), "produce"),
            "infrastructure failure from a Run error": (lambda runs: runs[2].update(outcome="infrastructure_failure"),
                                                        "produce"),
            "interruption flag hidden": (lambda runs: runs[2].update(interrupted=True), "produce"),
        }
        for label, (change, pattern) in cases.items():
            with self.subTest(label), self.assertRaisesRegex(evaluation.CorpusError, pattern):
                evaluation.validate_result(tampered(change))
        # A recorded interruption or infrastructure error decides the outcome at any phase.
        evaluation.validate_result(tampered(lambda runs: runs[2].update(outcome="interrupted", interrupted=True)))
        evaluation.validate_result(tampered(lambda runs: runs[0].update(
            outcome="infrastructure_failure", infrastructure_error="ApiError: HTTP 500", error="ApiError: HTTP 500")))


class DeterministicTest(unittest.TestCase):
    def run_failing_setup(self, failure, source_identity=None, server_revision=None):
        """Run the deterministic command until fixture Compose startup raises `failure`; return status, manifest, commands."""
        commands = []

        def fake_checked(command, **_):
            commands.append(list(command))
            if command[:2] == ["docker", "compose"] and "up" in command:
                raise failure
            if "diagnostics" in command:
                return json.dumps({"inference_usage": "SELECT 1"})
            return "27.0"
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / "manage"
            binary.write_bytes(b"not a real binary")
            output = Path(directory) / "deterministic.json"
            args = argparse.Namespace(
                corpus=evaluation.EVALUATION / "corpus.toml",
                task=["structured-data-overdue-totals"], comparison=["projection"], repeats=1, run_timeout=1.0,
                output=output, allow_unavailable_arms=False, parallel=1, binary=str(binary), execution_seed=181,
                server_revision=server_revision)
            identity = mock.patch.object(evaluation, "source_identity", side_effect=source_identity) \
                if source_identity else contextlib.nullcontext()
            with mock.patch.object(cli, "checked", side_effect=fake_checked), mock.patch.object(cli, "prepare_services"), identity, \
                    mock.patch.object(cli, "binary_migrations", return_value=cli.ROOT), \
                    mock.patch.object(cli.subprocess, "run", side_effect=lambda cmd, **kw: subprocess.CompletedProcess(cmd, 0, "--identity --migrations-dir --plan" if "--help" in cmd else None)), \
                    mock.patch.object(cli, "DEFAULT_OUTPUT", Path(directory)), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                status = cli.deterministic(args)
            return status, json.loads(output.read_text()), commands, binary

    def test_a_failed_setup_still_finalizes_the_reserved_manifest(self):
        servers = []

        def listen(*args):
            server = http.server.ThreadingHTTPServer(*args)
            self.addCleanup(server.server_close)
            servers.append(server)
            return server

        with mock.patch.object(fixture_module, "ThreadingHTTPServer", side_effect=listen):
            status, manifest, _, _ = self.run_failing_setup(
                subprocess.CalledProcessError(125, ["docker", "run"], "", "no such image"))
        self.assertEqual([s.fileno() for s in servers], [-1])
        self.assertEqual(status, 1)
        self.assertIn("CalledProcessError", manifest["error"], "the setup failure is recorded, not an empty file")
        self.assertEqual(manifest["runs"], [])

    def test_an_interrupt_cancels_queued_runs_and_keeps_finished_ones(self):
        stop = threading.Event()
        started, second = [], threading.Event()

        def execute(job):
            started.append(job)
            if job == 1:
                second.set()
                # An active Run sees `stop`, cancels itself and is recorded as interrupted.
                return "interrupted-1" if stop.wait(5) else "ran-1"
            return f"ran-{job}"

        def interrupted_wait(futures, *_, **__):
            second.wait(5)
            raise KeyboardInterrupt
        results = []
        with mock.patch.object(cli.concurrent.futures, "wait", side_effect=interrupted_wait), \
                self.assertRaises(KeyboardInterrupt):
            cli.run_parallel(execute, range(5), 1, stop, results)
        self.assertTrue(stop.is_set())
        self.assertEqual(results, ["ran-0", "interrupted-1"])
        self.assertEqual(started, [0, 1], "queued Runs never start after the interrupt")


class DeadlineTest(unittest.TestCase):
    def test_requests_and_retries_end_by_the_deadline(self):
        clock = Clock()
        timeouts = []

        def unavailable(method, path, body, token, timeout):
            timeouts.append(timeout)
            return 503, {"error": "busy"}
        api = runner.Api(unavailable, "deployment-administrator", sleep=clock.sleep, clock=clock).until(3.0)
        with self.assertRaises(runner.ApiError):
            api.get("/api/state")
        self.assertEqual(timeouts, [3.0, 1.0], "each timeout is the time left; no backoff crosses the deadline")
        clock.now = 3.0
        with self.assertRaises(runner.DeadlineExceeded):
            api.get("/api/state")
        self.assertEqual(len(timeouts), 2, "nothing is sent after the deadline")

    def test_a_request_stalled_past_the_deadline_cancels_the_run(self):
        value = corpus()
        planned = evaluation.plan(value, ["structured-data-overdue-totals"], ["projection"])[0]
        planned["corpus"] = value
        node = FakeNode(["RUNNING"])
        clock = Clock()
        stalled = []

        def stalling(method, path, body, token, timeout=None):
            if path == "/api/executions/run-1" and not stalled:
                stalled.append(timeout)
                clock.now += timeout  # the transport times out exactly at the deadline
                raise TimeoutError("timed out")
            return node.call(method, path, body, token)
        experiment = runner.Experiment(runner.Api(stalling, "deployment-administrator", clock=clock), "aidash://n", "evaluation", "fte0")
        experiment.token = "subject"
        observed = runner.run_task(experiment.api, experiment, planned, 1, {"id": "a", "version": "1.0.0"},
                                   timeout=5.0, clock=clock, sleep=clock.sleep)
        self.assertTrue(node.cancelled)
        self.assertTrue(observed["interrupted"])
        self.assertIsNone(observed["infrastructure_error"])
        self.assertEqual(observed["phase"], "CANCELLED")

    def test_database_passwords_never_reach_error_messages(self):
        text = ("Command '['docker', 'exec', '-e', 'PGPASSWORD=s3cr3t-value', 'pg']' failed; "
                "postgres://aidash:s3cr3t-value@127.0.0.1:5432/db; connection string: host=x password=s3cr3t-value")
        redacted = evaluation.redact_secrets(text, "s3cr3t-value")
        self.assertNotIn("s3cr3t-value", redacted)
        self.assertIn("PGPASSWORD=[redacted]", redacted)



class RedactionTest(unittest.TestCase):

    def test_a_failed_database_read_reports_a_redacted_message(self):
        error = subprocess.CalledProcessError(2, ["docker", "exec", "-e", "PGPASSWORD=pw-12345"],
                                              stderr="psql: error: password=pw-12345 rejected\n")
        with mock.patch.object(cli.subprocess, "run", side_effect=error):
            read = cli.usage_reader_for("pg", "db", "select 1")
            with self.assertRaises(RuntimeError) as raised:
                read("00000000-0000-0000-0000-000000000000")
        self.assertNotIn("pw-12345", str(raised.exception))
        self.assertIn("exit 2", str(raised.exception))

    def test_a_stalled_database_read_times_out_without_the_password(self):
        calls = []

        def stalled(command, **kwargs):
            calls.append(kwargs.get("timeout"))
            raise subprocess.TimeoutExpired(command, kwargs["timeout"])
        with mock.patch.object(cli.subprocess, "run", side_effect=stalled):
            read = cli.usage_reader_for("pg", "db", "select 1")
            with self.assertRaisesRegex(RuntimeError, "timed out") as raised:
                read("00000000-0000-0000-0000-000000000000")
        self.assertEqual(calls, [cli.USAGE_READ_TIMEOUT])
        self.assertNotIn("pw-12345", str(raised.exception))
        with mock.patch.object(cli.subprocess, "run", side_effect=stalled), \
                self.assertRaises(subprocess.TimeoutExpired) as raised:
            cli.checked(["docker", "exec", "-e", "PGPASSWORD=pw-12345"], timeout=1)
        self.assertNotIn("pw-12345", str(raised.exception))


if __name__ == "__main__":
    unittest.main()
