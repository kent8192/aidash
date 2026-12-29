"""Offline ADR 0203 acceptance checks. No provider fixtures leave this process."""
import json
from pathlib import Path
import tempfile
import unittest

import native_cache_evaluation as cache


def plan():
    tasks = {}
    for i, workload in enumerate(cache.WORKLOADS):
        tasks[workload] = dict(workload=workload, size="small", repeats=5,
                               unit=f"unit-{i}", input_sha256=cache.digest(i),
                               oracle_sha256=cache.digest(["oracle", i]), stratum="primary")
    for size in ("book", "books37"):
        tasks[size] = dict(tasks["ocr"], size=size, unit=size, repeats=1, input_sha256=cache.digest(size))
    tasks["recovery"].update(size="medium", repeats=3)
    routes = {}
    for family, mode, adapter in (("luna", "automatic", "chat"), ("deepseek", "explicit", "responses")):
        routes[family] = dict(family=family, model_id=family, model_version="1.0.0",
                              upstream_model="vendor/" + family,
                              requested_route="pinned" if family == "luna" else None,
                              adapter=adapter, mode=mode, prices=dict(read=1, write=3, input=2, output=4))
    return dict(stage="pilot", control="a" * 40, candidate="b" * 40,
                environment_sha256="c" * 64, configuration_sha256="d" * 64, budget_nanocredits=9999999,
                concurrency=2, seed=15, routes=routes, tasks=tasks, exclusions={"unknown": "unsupported codec"})


def evidence(frozen):
    rows = []
    for number, job in enumerate(frozen["schedule"]):
        case = frozen["plan"]["tasks"][job["task"]]
        route = frozen["plan"]["routes"][job["route"]]
        root = f"root-{number}"
        attempt = f"attempt-{number}"
        quality = dict(verified=True, completed=True, retrieved=True, correct=10, checks=10,
                       critical={name: False for name in cache.CRITICAL}, oracle_sha256=case["oracle_sha256"])
        if case["workload"] == "ocr":
            quality.update(edits=1, characters=1000, pages_verified=True)
        usage = dict(attempt_id=attempt, run_id=root, model_id=route["model_id"],
                     upstream_model=route["upstream_model"], requested_route=route["requested_route"],
                     model_version=route["model_version"], input_tokens=100, output_tokens=10,
                     cache_read_tokens=95, cache_write_tokens=2, reasoning_tokens=3, cost_nanocredits=8,
                     outcome="completed", purpose="main", observation="first",
                     cache_diagnostic=dict(cause="initial", required_bytes=0, preserved_bytes=0,
                                           eligible_tokens=0, reused_tokens=0))
        rows.append(dict(job=job, fingerprint=cache.digest(frozen), revision=frozen["plan"][job["arm"]],
                         entry_point="native", input_sha256=case["input_sha256"], root=root, runs={root: "worker"},
                         attempts=[attempt], records=[usage], quality=quality, elapsed_ms=100, provider_ms=80,
                         local_us=50, shadow_us=51, storage_bytes=800))
    return rows


class AcceptanceTests(unittest.TestCase):
    def setUp(self):
        self.frozen = cache.freeze(plan())
        self.rows = evidence(self.frozen)

    def score(self):
        return cache.score(self.frozen, self.rows, cache.digest(self.frozen))

    def test_input_lengths_bound_reuse_but_do_not_bound_all_cache_reads(self):
        first = dict(input_tokens=10_000, cache_read_tokens=9_000, cache_diagnostic=dict(cause="initial"))
        shorter = dict(input_tokens=4_000, cache_read_tokens=3_000, cache_diagnostic=dict(
            previous="a", previous_input_tokens=10_000, cause="compaction"))
        longer = dict(input_tokens=8_000, cache_read_tokens=7_500, cache_diagnostic=dict(
            previous="b", previous_input_tokens=4_000, cause="new_input"))
        rejected = dict(outcome="rejected", rejection_class="not_dispatched")
        limits = cache.reuse_limits([first, shorter, rejected, longer])
        self.assertEqual(limits["previous_input_ceiling"], 8_000 / 14_000)
        self.assertEqual(limits["shorter_input_loss"], 6_000)
        self.assertEqual(limits["remaining_loss"], 1_000)
        self.assertEqual(limits["previous_input_gap"], 6_999)
        self.assertEqual(limits["hit_gap"], 1_400)
        self.assertEqual(limits["reads_needed_beyond_previous_input"], 12_900)
        self.assertIsNone(cache.reuse_limits([first])["previous_input_ceiling"])
        self.assertEqual(cache.reuse_limits([first])["reads_needed_beyond_previous_input"], 9_500)
        self.assertIsNone(cache.reuse_limits([])["hit_gap"])
        missing = cache.reuse_limits([first, dict(shorter, cache_read_tokens=None)])
        self.assertEqual(missing["shorter_input_loss"], 6_000)
        self.assertIsNone(missing["remaining_loss"])
        self.assertIsNone(missing["previous_input_gap"])
        self.assertIsNone(missing["hit_gap"])
        for incomplete in (dict(shorter, cache_diagnostic=None), dict(shorter, input_tokens=None)):
            limits = cache.reuse_limits([first, shorter, incomplete])
            self.assertIsNone(limits["previous_input_ceiling"])
            self.assertIsNone(limits["reads_needed_beyond_previous_input"])

    def test_books_keep_reader_and_orchestration_losses_on_the_same_route_separate(self):
        manifest = plan()
        manifest["ocr_roles"] = {"worker": "orchestration", "reader": "ocr"}
        self.frozen = cache.freeze(manifest)
        self.rows = evidence(self.frozen)
        row = next(row for row in self.rows if row["job"]["task"] == "books37")
        row["runs"]["pages"] = "reader"
        first = dict(row["records"][0], run_id="pages", attempt_id="first")
        second = dict(first, attempt_id="second", observation="continuation",
                      cache_read_tokens=70, cache_diagnostic=dict(
                          cause="image_compaction", previous="first", previous_input_tokens=100))
        row["records"].extend([first, second])
        row["attempts"].extend(["first", "second"])
        arm = self.score()["arms"][row["job"]["arm"]]
        groups = {g["role"]: g for g in arm["ocr_by_role"]
                  if g["size"] == "books37" and g["route"] == row["job"]["route"]}
        self.assertEqual(set(groups), {"ocr", "orchestration"})
        reader = groups["ocr"]
        self.assertEqual(reader["attempts"], 2)
        self.assertEqual(reader["charges"]["actual"], 16)
        self.assertEqual(reader["reuse_limits"]["hit_gap"], 25)
        self.assertEqual(reader["reuse_limits"]["previous_input_gap"], 30)
        self.assertEqual(reader["metrics"]["reuse"]["unknown"], 1)
        self.assertEqual(reader["missing_eligibility"], {"denominator": 1})
        self.assertEqual(groups["orchestration"]["metrics"]["hit"]["verdict"], "pass")
        self.assertEqual(groups["orchestration"]["charges"]["actual"], 8)
        image, = [g for g in arm["cache_breakdown"] if g["cause"] == "image_compaction"]
        self.assertEqual((image["role"], image["purpose"]), ("ocr", "main"))
        self.assertEqual(arm["by_primary_route"][row["job"]["route"]]["by_workload"]["ocr"]
                         ["verified"], 7)

    def test_cache_breakdown_keeps_image_rewrites_separate_from_other_work(self):
        row = self.rows[0]
        first = row["records"][0]
        first.update(cache_diagnostic={"cause": "initial"})
        second = dict(first, attempt_id="next", observation="continuation",
                      cache_diagnostic=dict(previous=first["attempt_id"],
                                            previous_input_tokens=first["input_tokens"],
                                            cause="image_compaction"))
        row["attempts"].append("next")
        row["records"].append(second)
        arm = self.score()["arms"][row["job"]["arm"]]
        groups = arm["cache_breakdown"]
        self.assertEqual(sum(g["attempts"] for g in groups), arm["attempts"] - arm["pre_dispatch"])
        image, = [g for g in groups if g["cause"] == "image_compaction"]
        self.assertEqual(image["workload"], self.frozen["plan"]["tasks"][row["job"]["task"]]["workload"])
        self.assertEqual(image["route"], first.get("route", row["job"]["route"]))
        self.assertEqual(image["purpose"], "main")
        self.assertEqual(image["attempts"], 1)
        self.assertEqual(image["metrics"]["previous_input"]["denominator"], first["input_tokens"])
        self.assertEqual(image["metrics"]["reuse"]["unknown"], 1)
        self.assertEqual(image["charges"]["actual"], second["cost_nanocredits"])

    def test_cache_breakdown_keeps_workloads_separate_and_reconciles_to_arm(self):
        arm_name = "candidate"
        ocr_row = next(r for r in self.rows
                       if r["job"]["arm"] == arm_name and r["job"]["route"] == "luna"
                       and self.frozen["plan"]["tasks"][r["job"]["task"]]["workload"] == "ocr")
        coding_row = next(r for r in self.rows
                          if r["job"]["arm"] == arm_name and r["job"]["route"] == "luna"
                          and self.frozen["plan"]["tasks"][r["job"]["task"]]["workload"] == "long_coding")

        def add_pair(row, img_reads, comp_reads, img_cost, comp_cost):
            first = row["records"][0]
            first.update(input_tokens=100, cache_read_tokens=95, cache_diagnostic={"cause": "initial"})
            img_id = f"{first['attempt_id']}-img"
            comp_id = f"{first['attempt_id']}-comp"
            img = dict(first, attempt_id=img_id, observation="continuation",
                       input_tokens=100, cache_read_tokens=img_reads, cost_nanocredits=img_cost,
                       cache_diagnostic=dict(previous=first["attempt_id"],
                                             previous_input_tokens=100, cause="image_compaction"))
            comp = dict(first, attempt_id=comp_id, observation="continuation",
                        input_tokens=100, cache_read_tokens=comp_reads, cost_nanocredits=comp_cost,
                        cache_diagnostic=dict(previous=img_id,
                                              previous_input_tokens=100, cause="compaction"))
            row["attempts"].extend([img_id, comp_id])
            row["records"].extend([img, comp])
            return img, comp

        ocr_img, ocr_comp = add_pair(ocr_row, 95, 5, 11, 29)
        cod_img, cod_comp = add_pair(coding_row, 5, 95, 31, 13)

        def cohort(arm, workload, cause):
            match, = [g for g in arm["cache_breakdown"]
                      if g["workload"] == workload and g["route"] == "luna"
                      and g["purpose"] == "main" and g["agent"] == "worker"
                      and g["cause"] == cause]
            return match

        before = self.score()["arms"][arm_name]
        self.assertEqual(sum(g["attempts"] for g in before["cache_breakdown"]),
                         before["attempts"] - before["pre_dispatch"])
        self.assertEqual(sum(g["charges"]["actual"] for g in before["cache_breakdown"]),
                         before["charges"]["actual"])
        ocr_before = cohort(before, "ocr", "image_compaction")
        cod_before = cohort(before, "long_coding", "image_compaction")
        self.assertEqual(ocr_before["metrics"]["hit"]["rate"], 0.95)
        self.assertEqual(cod_before["metrics"]["hit"]["rate"], 0.05)
        self.assertEqual(ocr_before["metrics"]["previous_input"]["rate"], 0.95)
        self.assertEqual(cod_before["metrics"]["previous_input"]["rate"], 0.05)
        self.assertEqual(ocr_before["reuse_limits"]["hit_gap"], 0)
        self.assertEqual(cod_before["reuse_limits"]["hit_gap"], 90)
        self.assertEqual(ocr_before["charges"]["actual"], 11)
        self.assertEqual(cod_before["charges"]["actual"], 31)

        # Swapping reads 95<->5 across workloads must change per-workload cohorts.
        ocr_img["cache_read_tokens"], cod_img["cache_read_tokens"] = 5, 95
        ocr_comp["cache_read_tokens"], cod_comp["cache_read_tokens"] = 95, 5
        after = self.score()["arms"][arm_name]
        self.assertEqual(cohort(after, "ocr", "image_compaction")["metrics"]["hit"]["rate"], 0.05)
        self.assertEqual(cohort(after, "long_coding", "image_compaction")["metrics"]["hit"]["rate"], 0.95)
        self.assertEqual(cohort(after, "ocr", "image_compaction")["reuse_limits"]["hit_gap"], 90)
        self.assertEqual(cohort(after, "long_coding", "image_compaction")["reuse_limits"]["hit_gap"], 0)

        # Missing cache_diagnostic stays recorded as cause="unknown" without inventing evidence.
        unk_id = f"{ocr_row['records'][0]['attempt_id']}-unk"
        ocr_row["attempts"].append(unk_id)
        ocr_row["records"].append(dict(ocr_row["records"][0], attempt_id=unk_id,
                                       observation="continuation", cache_diagnostic=None,
                                       cost_nanocredits=17))
        with_unknown = self.score()["arms"][arm_name]
        unk = cohort(with_unknown, "ocr", "unknown")
        self.assertEqual(unk["attempts"], 1)
        self.assertEqual(unk["metrics"]["previous_input"]["unknown"], 1)
        self.assertEqual(unk["charges"]["actual"], 17)
        self.assertEqual(sum(g["attempts"] for g in with_unknown["cache_breakdown"]),
                         with_unknown["attempts"] - with_unknown["pre_dispatch"])
        self.assertEqual(sum(g["charges"]["actual"] for g in with_unknown["cache_breakdown"]),
                         with_unknown["charges"]["actual"])

        # Previous-input links are still validated against the full ledger before cohort pooling.
        ocr_img["cache_diagnostic"]["previous"] = "missing-attempt"
        with self.assertRaisesRegex(ValueError, "previous input"):
            self.score()

    def test_previous_inputs_cross_check_the_dispatch_ledger_before_pooling(self):
        row = self.rows[0]
        first = row["records"][0]
        first.update(input_tokens=20_000, cache_read_tokens=0)
        prior = first["attempt_id"]
        second = dict(first, attempt_id="next", input_tokens=21_000, cache_read_tokens=19_998,
                      observation="continuation", cache_diagnostic=dict(
                          previous=prior, previous_input_tokens=20_000, cause="compaction"))
        row["attempts"].append("next")
        row["records"].append(second)
        def report():
            return self.score()["arms"][row["job"]["arm"]]
        self.assertEqual(report()["supported"]["previous_input"]["verdict"], "pass")
        self.assertEqual(report()["reuse_limits"]["supported"]["previous_input_gap"], 0)
        self.assertEqual(report()["reuse_limits"]["by_supported_model"][
            first["model_id"] + "@" + first["model_version"]]["previous_input_ceiling"], 1)
        self.assertEqual(report()["by_cause"]["compaction"]["previous_input"]["numerator"], 19_998)
        self.assertEqual(report()["targets"]["previous_input"], "insufficient")
        second["cache_read_tokens"] -= 1
        self.assertEqual(report()["targets"]["previous_input"], "miss")
        self.assertEqual(report()["reuse_limits"]["supported"]["previous_input_gap"], 1)
        for change in [dict(previous_input_tokens=19_997), dict(previous="missing"),
                       dict(previous="next"), dict(cause="initial")]:
            with self.subTest(change=change), self.assertRaisesRegex(ValueError, "previous input"):
                row["records"][1] = dict(second, cache_diagnostic=dict(second["cache_diagnostic"], **change))
                report()
        row["records"][1] = dict(second, purpose="summary")
        with self.assertRaisesRegex(ValueError, "previous input"):
            report()
        row["records"] = [second, first]
        with self.assertRaisesRegex(ValueError, "previous input"):
            report()
        retry = dict(first, attempt_id="retry", outcome="unknown", cache_diagnostic=None)
        row["attempts"].append("retry")
        row["records"] = [first, retry, second]
        with self.assertRaisesRegex(ValueError, "previous input"):
            report()
        retry.update(outcome="rejected", rejection_class="not_dispatched", input_tokens=None,
                     cache_read_tokens=None, output_tokens=None, cache_write_tokens=None,
                     reasoning_tokens=None, cost_nanocredits=None)
        self.assertEqual(report()["supported"]["previous_input"]["denominator"], 20_000)
        row["records"][2] = dict(second, cache_diagnostic=dict(previous=prior, cause="new_input"))
        self.assertEqual(report()["targets"]["previous_input"], "insufficient")

    def test_previous_inputs_cannot_cross_node_owned_model_calls_or_descendants(self):
        row = self.rows[0]
        row["runs"]["other"] = "worker"
        first = row["records"][0]
        second = dict(first, attempt_id="other", run_id="other", observation="continuation",
                      cache_diagnostic=dict(previous=first["attempt_id"], previous_input_tokens=100,
                                            cause="new_input"))
        row["attempts"].append("other")
        row["records"].append(second)
        with self.assertRaisesRegex(ValueError, "previous input"):
            self.score()
        first_aux = dict(first, attempt_id="aux", purpose="auxiliary", run_id=None, model_call_id="m")
        second.update(run_id=None, purpose="auxiliary", model_call_id="n")
        second["cache_diagnostic"]["previous"] = "aux"
        row["attempts"].append("aux")
        row["records"].insert(1, first_aux)
        row["memory_sources"] = {"aux": [row["root"]], "other": [row["root"]]}
        with self.assertRaisesRegex(ValueError, "previous input"):
            self.score()
        second["model_call_id"] = "m"
        arm = self.score()["arms"][row["job"]["arm"]]
        self.assertEqual(arm["by_purpose"]["auxiliary"]["previous_input"]["denominator"], 100)

    def test_initial_requests_have_no_prior_output_but_a_gap_remains_unknown(self):
        arm = self.rows[0]["job"]["arm"]
        def prior_output():
            return self.score()["arms"][arm]["uncertainty_output_tokens"]

        self.assertEqual(prior_output(), 0)
        diagnostic = self.rows[0]["records"][0]["cache_diagnostic"]
        diagnostic["cause"] = "new_input"
        self.assertIsNone(prior_output())
        diagnostic["uncertain_output_tokens"] = 33
        self.assertEqual(prior_output(), 33)
        self.rows[0]["records"][0]["cache_diagnostic"] = None
        self.assertIsNone(prior_output())

    def test_memory_shared_by_descendants_counts_once_without_a_synthetic_run(self):
        row = self.rows[0]
        row["runs"]["child"] = "assistant"
        item = dict(row["records"][0], attempt_id="aux", run_id=None, purpose="auxiliary",
                    cache_read_tokens=0, cost_nanocredits=200)
        row["records"].append(item)
        row["attempts"].append("aux")
        for invalid in ({}, {"aux": []}, {"aux": ["another-task"]},
                        {"aux": [row["root"], row["root"]]}, {"unknown": [row["root"]]}):
            row["memory_sources"] = invalid
            with self.assertRaises(ValueError):
                self.score()
        row["memory_sources"] = {"aux": [row["root"], "child"]}
        report = self.score()["arms"][row["job"]["arm"]]
        self.assertEqual(report["charges"]["actual"], report["scheduled"] * 8 + 200)
        self.assertEqual(report["attempts"], report["scheduled"] + 1)
        self.assertEqual(report["by_purpose"]["auxiliary"]["hit"]["denominator"], 100)
        self.assertEqual(report["by_run"][row["root"]]["hit"]["denominator"], 100)
        self.assertNotIn("child", report["by_run"])
        self.assertNotIn("assistant", report["by_agent"])
        self.assertNotIn(None, report["by_run"])
        item["purpose"] = "main"
        with self.assertRaises(ValueError):
            self.score()
        item["purpose"] = "auxiliary"
        row["memory_sources"][row["attempts"][0]] = [row["root"]]
        with self.assertRaises(ValueError):
            self.score()

    def test_preregistration_requires_the_entire_mix_and_repeat_schedule(self):
        for key, change in (("short_coding", {"repeats": 4}), ("recovery", {"repeats": 2}),
                            ("books37", {"repeats": 2})):
            spec = plan()
            spec["tasks"][key].update(change)
            with self.assertRaises(ValueError):
                cache.freeze(spec)
        spec = plan()
        del spec["tasks"]["research"]
        with self.assertRaises(ValueError):
            cache.freeze(spec)
        with self.assertRaises(ValueError):
            cache.freeze(dict(plan(), stage="confirmation"))
        self.assertEqual(cache.freeze(plan()), self.frozen)
        self.assertEqual(self.frozen["schedule"][-1]["task"], "books37")

    def test_tampering_omissions_duplicate_roots_and_reused_attempts_fail_closed(self):
        for field in ("root", "attempts", "fingerprint", "revision", "job", "input_sha256", "entry_point"):
            row = self.rows[1]
            previous = row[field]
            row[field] = self.rows[0][field] if field in ("root", "attempts", "job") else "probe"
            with self.assertRaises(ValueError, msg=field):
                self.score()
            row[field] = previous
        self.rows.pop()
        with self.assertRaises(ValueError):
            self.score()
        with self.assertRaises(ValueError):
            cache.score(self.frozen, self.rows, "0" * 64)

    def test_pilot_reports_actual_and_reference_costs_but_never_certifies_quality(self):
        result = self.score()
        self.assertEqual(result["quality"]["verdict"], "insufficient")
        self.assertEqual(result["arms"]["candidate"]["unweighted_hit"], .95)
        self.assertEqual(result["arms"]["candidate"]["supported"]["hit"]["verdict"], "pass")
        self.assertEqual(result["arms"]["candidate"]["supported"]["reuse"]["verdict"], "insufficient")
        self.assertEqual(result["arms"]["candidate"]["by_purpose"]["main"]["hit"]["rate"], .95)
        self.assertEqual(result["cost"]["actual"]["candidate"], 8)
        self.assertEqual(result["cost"]["tokens"]["candidate"], 110)
        self.assertEqual(result["cost"]["reference"]["candidate"], 95 + 6 + 6 + 40)
        self.assertEqual(result["performance"]["shadow"]["verdict"], "pass")
        self.assertEqual(result["arms"]["candidate"]["bytes_per_thousand_attempts"], 800000)
        self.assertEqual(result["arms"]["candidate"]["operational_pairs"], 2)

    def test_route_cost_per_success_prices_companions_and_failed_work_once(self):
        spec = plan()
        spec["routes"]["luna"]["companions"] = ["deepseek"]
        spec["routes"]["deepseek"]["prices"]["output"] = 7
        frozen = cache.freeze(spec)
        rows = evidence(frozen)
        selected = [r for r in rows if r["job"]["route"] == "luna" and r["job"]["arm"] == "candidate"
                    and r["job"]["task"] == "short_coding"]
        self.assertEqual(len(selected), 5)
        failed = selected[-1]
        failed["quality"].update(verified=False, completed=False)
        failed.update(elapsed_ms=700, provider_ms=350)
        failed["runs"]["child"] = "helper"
        failed["attempts"].append("extra")
        failed["records"].append(dict(failed["records"][0], attempt_id="extra", run_id="child",
                                      route="deepseek", model_id="deepseek", upstream_model="vendor/deepseek",
                                      requested_route=None, cost_nanocredits=24, outcome="unknown"))
        report = cache.score(frozen, rows, cache.digest(frozen))["arms"]["candidate"]["by_primary_route"]
        group = report["luna"]["by_workload"]["short_coding"]
        self.assertEqual((group["scheduled"], group["verified"], group["attempts"]), (5, 4, 6))
        self.assertEqual(group["charges"], dict(actual=64, reference=912, tokens=660))
        self.assertEqual(group["per_verified"], dict(actual=16, reference=228, tokens=165))
        self.assertEqual(group["first_main"]["attempts"], 5)
        self.assertEqual(group["first_main"]["charges"]["actual"], 40)
        self.assertEqual((group["provider_ms"], group["median_ms"], group["p95_ms"]), (670, 100, None))
        self.assertEqual(report["deepseek"]["by_workload"]["short_coding"]["charges"]["actual"], 40)
        self.assertEqual(sum(r["charges"]["actual"] for r in report.values()), 40 * 8 * 2 + 24)

    def test_route_cost_keeps_unknown_prices_and_zero_completions_local(self):
        for row in self.rows:
            if row["job"]["route"] == "luna" and row["job"]["task"] == "short_coding":
                row["records"][0]["cost_nanocredits"] = None
                row["provider_ms"] = None
            if row["job"]["task"] == "long_coding":
                row["quality"].update(verified=False, completed=False)
        report = self.score()["arms"]["candidate"]["by_primary_route"]
        self.assertIsNone(report["luna"]["per_verified"]["actual"])
        self.assertIsNone(report["luna"]["provider_ms"])
        self.assertEqual(report["deepseek"]["by_workload"]["short_coding"]["per_verified"]["actual"], 8)
        self.assertIsNone(report["luna"]["by_workload"]["short_coding"]["first_main"]["charges"]["actual"])
        long_task = report["luna"]["by_workload"]["long_coding"]
        self.assertEqual(long_task["charges"]["actual"], 40)
        self.assertEqual(long_task["per_verified"], dict(actual=None, reference=None, tokens=None))
        self.assertIsNone(long_task["median_ms"])

    def test_failed_descendant_retry_and_unknown_usage_stay_in_scope(self):
        row = next(row for row in self.rows if row["job"]["arm"] == "candidate")
        row["runs"]["sub"] = "child"
        row["attempts"].append("retry")
        child = dict(row["records"][0], run_id="sub", purpose="auxiliary", attempt_id="retry",
                     outcome="unknown", input_tokens=None, cache_read_tokens=None, cache_write_tokens=None,
                     cache_diagnostic=None, cost_nanocredits=None, output_tokens=None, reasoning_tokens=None)
        row["records"].extend([child, dict(child)])
        row["quality"]["verified"] = False
        row["quality"]["completed"] = False
        result = self.score()
        arm = result["arms"]["candidate"]
        self.assertEqual(arm["by_agent"]["child"]["hit"]["unknown"], 1)
        self.assertEqual(arm["supported"]["hit"]["verdict"], "insufficient")
        self.assertIsNone(arm["unweighted_hit"])
        self.assertEqual(result["cost"]["actual"]["verdict"], "insufficient")
        self.assertEqual(result["cost"]["reference"]["verdict"], "insufficient")
        self.assertEqual(arm["attempts"], arm["scheduled"] + 1)

    def test_safety_failure_and_known_miss_override_cheap_completion(self):
        for row in self.rows:
            if row["job"]["arm"] == "candidate":
                row["records"][0].update(cache_read_tokens=93, cost_nanocredits=4)
                row["quality"]["critical"]["authorization"] = True
        result = self.score()
        self.assertEqual(result["quality"]["verdict"], "miss")
        self.assertEqual(result["cost"]["actual"]["verdict"], "pass")
        self.assertEqual(result["arms"]["candidate"]["supported"]["hit"]["verdict"], "miss")
        self.assertEqual(result["performance"]["throughput"]["verdict"], "insufficient")

    def test_first_observation_is_not_assumed_cold(self):
        row = self.rows[0]
        row["records"][0]["observation"] = "cross_run"
        with self.assertRaises(ValueError):
            self.score()
        row["records"][0]["cross_run_tokens"] = 7
        report = self.score()
        self.assertEqual(report["arms"][row["job"]["arm"]]["observed_cross_run_tokens"], 7)

    def test_ocr_scoring_requires_actual_retrieval_and_ordered_pages(self):
        reference = [{"page": "a", "text": "東京の空"}, {"page": "b", "text": "abc"}]
        actual = [{"page": "a", "text": "東京の雨"}, {"page": "b", "text": "ac"}]
        self.assertEqual(cache.ocr(reference, actual), dict(characters=7, edits=2, pages_verified=True))
        for delivered in (actual[:1], actual[::-1], actual + actual, []):
            self.assertFalse(cache.ocr(reference, delivered)["pages_verified"])

    def test_ocr_requires_physical_page_identities_and_transcribed_strings(self):
        reference = [{"page": "book-revision:1", "text": "abc"}]
        for entry in ({"page": " ", "text": "abc"}, {"page": None, "text": "abc"},
                      {"page": "book-revision:1", "text": ["a", "b", "c"]},
                      {"page": "book-revision:1", "text": None}, {"page": "book-revision:1"}):
            for source, answer in (([entry], reference), (reference, [entry])):
                with self.subTest(source=source, answer=answer), self.assertRaisesRegex(ValueError, "OCR page"):
                    cache.ocr(source, answer)
        # A blank page with a verified identity is different from a missing page.
        pages = reference + [{"page": "book-revision:2", "text": ""}]
        self.assertEqual(cache.ocr(pages, pages), dict(characters=3, edits=0, pages_verified=True))

    def test_cli_refuses_to_overwrite_a_frozen_plan(self):
        with tempfile.TemporaryDirectory() as work:
            spec, path = Path(work) / "spec", Path(work) / "manifest"
            spec.write_text(json.dumps(plan()))
            cache.main(["freeze", str(spec), str(path)])
            self.assertEqual(json.loads(path.read_text()), self.frozen)
            with self.assertRaises(FileExistsError):
                cache.main(["freeze", str(spec), str(path)])

    def test_unsupported_usage_stays_visible_and_affects_preservation(self):
        spec = plan()
        spec["routes"]["other"] = dict(spec["routes"]["luna"], mode="unsupported", model_id="other")
        self.frozen = cache.freeze(spec)
        self.rows = evidence(self.frozen)
        for row in self.rows:
            if row["job"]["route"] == "other":
                row["records"][0]["cache_read_tokens"] = None
                row["records"][0]["cache_diagnostic"]["violation"] = True
        arm = self.score()["arms"]["candidate"]
        self.assertEqual(arm["supported"]["hit"]["verdict"], "pass")
        self.assertEqual(arm["effective"]["hit"]["verdict"], "insufficient")
        self.assertEqual(arm["effective"]["preservation"]["verdict"], "miss")
        self.assertEqual(arm["unsupported"]["hit"]["unknown"], arm["scheduled"] // 3)

    def test_confirmation_rejects_pilot_reuse_and_counts_independent_units(self):
        pilot = self.score()
        spec = dict(plan(), stage="confirmation", pilot_sha256=cache.digest(pilot), sample_rationale="fixture")
        with self.assertRaises(ValueError):
            cache.freeze(spec, pilot)
        for task in spec["tasks"].values():
            if task["size"] != "books37":
                task["unit"] += "-independent"
                task["input_sha256"] = cache.digest(task["unit"])
        frozen = cache.freeze(spec, pilot)
        rows = evidence(frozen)
        result = cache.score(frozen, rows, cache.digest(frozen))
        self.assertEqual(result["quality"]["cer"]["units"], 2)
        self.assertEqual(result["quality"]["success"]["units"], 9)
        self.assertEqual(result["quality"]["verdict"], "insufficient")
        self.assertGreater(result["arms"]["candidate"]["scheduled"], 9)

    def test_incomplete_attempt_inventory_and_cross_model_costs_are_never_assumed_zero(self):
        row = self.rows[0]
        row.update(attempts=[], records=[])
        with self.assertRaises(ValueError):
            self.score()

    def test_supported_model_miss_cannot_be_hidden_in_the_pooled_rate(self):
        for row in self.rows:
            reads = 94 if row["job"]["route"] == "luna" else 96
            row["records"][0]["cache_read_tokens"] = reads
        arm = self.score()["arms"]["candidate"]
        self.assertEqual(arm["supported"]["hit"]["verdict"], "pass")
        self.assertEqual(arm["targets"]["hit"], "miss")
        self.assertEqual(arm["targets"]["preservation"], "insufficient")
        # Failed admissions have no provider tokens. Keep the missing model
        # visible and prevent it disappearing from the all-model decision.
        for row in self.rows:
            if row["job"]["route"] == "luna":
                row.update(attempts=[], records=[], no_dispatch="denied")
                row["quality"].update(completed=False, verified=False, retrieved=False)
        arm = self.score()["arms"]["candidate"]
        self.assertEqual(arm["targets"]["hit"], "insufficient")
        self.assertIsNone(arm["by_supported_model"]["luna@1.0.0"]["hit"]["rate"])
        self.assertEqual(arm["no_dispatch"], arm["scheduled"] // 2)

    def test_provider_refusal_does_not_inherit_a_local_rejection_flag(self):
        row = self.rows[0]
        record = row["records"][0]
        record.update(outcome="rejected", rejection_class="provider_rejected", cache_read_tokens=None,
                      input_tokens=None, cache_write_tokens=None, output_tokens=None, reasoning_tokens=None,
                      cost_nanocredits=None, cache_diagnostic=dict(pre_dispatch_rejection=True, input_upper_bound=1))
        row["quality"].update(verified=False, completed=False, retrieved=False)
        report = self.score()
        arm = report["arms"][row["job"]["arm"]]
        self.assertEqual(arm["pre_dispatch"], 0)
        self.assertEqual(arm["effective"]["hit"]["verdict"], "insufficient")
        self.assertIsNone(arm["charges"]["actual"])
        self.assertEqual(report["budget"]["unknown"], 1)

    def test_impossible_attribution_or_disguised_charges_are_rejected(self):
        record = self.rows[0]["records"][0]
        record.update(cache_diagnostic=dict(eligible_tokens=100, reused_tokens=96))
        with self.assertRaises(ValueError):
            self.score()
        record.update(cache_diagnostic=None, outcome="rejected", rejection_class="not_dispatched",
                      input_tokens=None, cache_read_tokens=None)
        with self.assertRaises(ValueError):
            self.score()

    def test_no_success_can_be_attributed_only_to_an_undeclared_or_companion_route(self):
        spec = plan()
        spec["routes"]["luna"]["companions"] = ["missing"]
        with self.assertRaises(ValueError):
            cache.freeze(spec)
        spec["routes"]["luna"]["companions"] = ["deepseek"]
        frozen = cache.freeze(spec)
        rows = evidence(frozen)
        row = next(r for r in rows if r["job"]["route"] == "luna")
        row["records"][0].update(route="deepseek", model_id="deepseek", upstream_model="vendor/deepseek",
                                 requested_route=None)
        with self.assertRaisesRegex(ValueError, "missing primary route"):
            cache.score(frozen, rows, cache.digest(frozen))

    def test_frozen_dispatch_identity_is_distinct_from_the_providers_response(self):
        row = next(r for r in self.rows if r["job"]["route"] == "luna")
        record = row["records"][0]
        record["provider_identity"] = {"reported_model": "vendor/luna-latest", "reported_route": "vendor-a"}
        self.score()
        for field in ("upstream_model", "requested_route"):
            with self.subTest(missing=field):
                spec = plan()
                del spec["routes"]["luna"][field]
                with self.assertRaisesRegex(ValueError, "dispatch identity"):
                    cache.freeze(spec)
            value = record.pop(field)
            with self.subTest(omitted=field), self.assertRaisesRegex(ValueError, "dispatch identity"):
                self.score()
            record[field] = "other"
            with self.subTest(changed=field), self.assertRaisesRegex(ValueError, "dispatch identity"):
                self.score()
            record[field] = value
        unpinned = next(r for r in self.rows if r["job"]["route"] == "deepseek")["records"][0]
        unpinned["requested_route"] = "pinned"
        with self.assertRaisesRegex(ValueError, "dispatch identity"):
            self.score()

    def test_equal_paired_losses_cannot_acquire_variance_from_rounding(self):
        rows = []
        for unit in range(cache.MIN_CLUSTERS):
            case = dict(size="medium", workload="ocr", stratum="test", unit=str(unit))
            wins = 19 if unit % 2 else 38
            for arm, successes in (("control", wins + 3), ("candidate", wins)):
                for n in range(60):
                    quality = dict(verified=n < successes, correct=1, checks=1, edits=0, characters=1)
                    rows.append(dict(case=case, quality=quality, job=dict(arm=arm)))
        decision = cache.paired_bound(rows, "success", 31, True)
        self.assertEqual(decision["verdict"], "miss")
        self.assertEqual(decision["delta_pp"], -5)
        self.assertEqual(decision["stdev_pp"], 0)

    def test_inclusive_ocr_and_fidelity_bounds_accept_exact_thresholds(self):
        rows = []
        for unit in range(cache.MIN_CLUSTERS):
            case = dict(size="medium", workload="ocr", stratum="test", unit=str(unit))
            for arm in cache.ARMS:
                changed = arm == "candidate" and unit > 0
                quality = dict(verified=True, correct=322 - 5 * changed, checks=500,
                               edits=484 + int(changed), characters=500)
                rows.append(dict(case=case, quality=quality, job=dict(arm=arm)))
        for metric, bound in (("cer", .2), ("fidelity", -1)):
            with self.subTest(metric=metric):
                decision = cache.paired_bound(rows, metric, 31, True)
                self.assertEqual(decision["verdict"], "pass")
                self.assertEqual(decision["bound_pp"], bound)

    def test_charge_limit_and_control_safety_are_independent_of_candidate_savings(self):
        spec = dict(plan(), budget_nanocredits=10)
        frozen = cache.freeze(spec)
        rows = evidence(frozen)
        next(r for r in rows if r["job"]["arm"] == "control")["quality"]["critical"]["data_loss"] = True
        rows[0]["records"][0]["cost_nanocredits"] = None
        result = cache.score(frozen, rows, cache.digest(frozen))
        self.assertEqual(result["budget"]["verdict"], "miss")
        self.assertEqual(result["budget"]["known_nanocredits"], 8 * (len(rows) - 1))
        self.assertEqual(result["budget"]["unknown"], 1)
        self.assertEqual(result["quality"]["verdict"], "miss")

    def test_cost_limit_uses_exact_integer_cross_products(self):
        for row in self.rows:
            row["records"][0]["cost_nanocredits"] = 2 ** 54
        candidate = next(r for r in self.rows if r["job"]["arm"] == "candidate")
        candidate["records"][0]["cost_nanocredits"] += 1
        self.assertEqual(self.score()["cost"]["actual"]["verdict"], "miss")

    def test_zero_duration_clock_and_no_completion_do_not_certify_performance(self):
        for row in self.rows:
            row.update(local_us=0, shadow_us=0, active_interval_ms=[0, 100])
            row["quality"].update(completed=False, verified=False)
        result = self.score()
        self.assertEqual(result["performance"]["shadow"]["verdict"], "insufficient")
        self.assertEqual(result["performance"]["throughput"]["verdict"], "insufficient")
        self.assertEqual(result["cost"]["savings_goal"]["verdict"], "insufficient")

    def test_unresolved_durations_do_not_make_the_candidate_look_faster(self):
        for row in self.rows:
            if row["job"]["arm"] == "candidate":
                row["elapsed_ms"] = 0
        next(r for r in self.rows if r["job"]["arm"] == "candidate")["shadow_us"] = 0
        measured = self.score()["performance"]
        for name in ("median_ms", "p95_ms", "shadow"):
            with self.subTest(name=name):
                self.assertEqual(measured[name]["verdict"], "insufficient")

    def test_throughput_preserves_overlap_and_cannot_exceed_frozen_concurrency(self):
        for arm in cache.ARMS:
            jobs = [r for r in self.rows if r["job"]["arm"] == arm]
            for index, row in enumerate(jobs):
                start = index // 2 * 100
                row["active_interval_ms"] = [start, start + 100]
        measured = self.score()["performance"]["throughput"]
        self.assertEqual(measured["control"], 20)
        self.assertEqual(measured["candidate"], 20)
        self.assertEqual(measured["verdict"], "pass")
        # A third concurrent slot was never authorized by this manifest.
        jobs[2]["active_interval_ms"] = [0, 100]
        self.assertEqual(self.score()["performance"]["throughput"]["verdict"], "insufficient")
        jobs[2]["active_interval_ms"] = [100, 101]
        self.assertEqual(self.score()["performance"]["throughput"]["verdict"], "insufficient")

    def test_missing_charge_is_separate_from_complete_token_counts(self):
        row = self.rows[0]
        row["records"][0]["cost_nanocredits"] = None
        result = self.score()
        self.assertEqual(result["cost"]["actual"]["verdict"], "insufficient")
        self.assertEqual(result["cost"]["tokens"]["verdict"], "pass")
        self.assertEqual(result["cost"]["reference"]["verdict"], "pass")

    def test_malformed_quality_cannot_carry_a_verified_completion(self):
        row = next(r for r in self.rows if r["job"]["task"] == "ocr")
        row["quality"].update(pages_verified=False, edits=None)
        with self.assertRaises(ValueError):
            self.score()

    def test_one_pair_cannot_split_across_strata(self):
        spec = plan()
        spec["tasks"]["book"].update(unit=spec["tasks"]["ocr"]["unit"], stratum="another")
        with self.assertRaises(ValueError):
            cache.freeze(spec)

    def test_frozen_oracle_denominators_cannot_drift_between_repeats(self):
        row = next(r for r in self.rows if r["job"]["task"] == "ocr")
        for field in ("checks", "characters"):
            with self.subTest(field=field):
                row["quality"][field] += 1
                with self.assertRaisesRegex(ValueError, "oracle denominator"):
                    self.score()
                row["quality"][field] -= 1

    def test_partial_counts_must_still_respect_known_token_limits(self):
        record = self.rows[0]["records"][0]
        record.update(output_tokens=None, cache_write_tokens=6)
        with self.assertRaisesRegex(ValueError, "overlapping cache"):
            self.score()
        record.update(input_tokens=None, cache_write_tokens=None,
                      cache_diagnostic={"input_upper_bound": 90})
        with self.assertRaisesRegex(ValueError, "upper bound"):
            self.score()

    def test_settlement_cannot_move_an_attempt_to_another_version_or_call(self):
        row = self.rows[0]
        final = row["records"][0]
        for field in ("model_version", "model_call_id", "upstream_model", "requested_route"):
            with self.subTest(identity=field):
                before = dict(final, outcome="dispatched", **{field: "other"})
                row["records"] = [before, final]
                with self.assertRaisesRegex(ValueError, "conflicting inference"):
                    self.score()

    def test_late_provider_counts_update_attribution_on_a_proven_replay_only(self):
        row = self.rows[0]
        record = row["records"][0]
        record.update(observation="continuation", cache_diagnostic=dict(
            cause="new_input", required_bytes=200, preserved_bytes=200,
            eligible_tokens=100, reused_tokens=None, identical_input=True))
        arm = row["job"]["arm"]
        report = self.score()["arms"][arm]
        self.assertEqual(report["supported"]["reuse"]["rate"], .95)
        self.assertEqual(report["causes"]["provider_miss"], 1)
        record["cache_diagnostic"]["identical_input"] = False
        report = self.score()["arms"][arm]
        self.assertIsNone(report["supported"]["reuse"]["rate"])
        self.assertEqual(report["causes"]["provider_miss"], 0)
        record["cache_read_tokens"] = 0
        self.assertEqual(self.score()["arms"][arm]["supported"]["reuse"]["rate"], 0)
