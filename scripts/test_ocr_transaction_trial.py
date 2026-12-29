"""Acceptance cases for the single-book throughput decision."""

import unittest

from ocr_transaction_trial import END, HOUR, database_delta, provider_stats, summarize


def fixture():
    return {
        "sha": "a" * 40,
        "model": "fixture@1",
        "authentication": "test",
        "book_sha256": "1" * 64,
        "page_count": 360,
        "concurrency": 8,
        "exhausted": False,
        "covered_seconds": END,
        "interruptions": [],
        "violations": [],
        "submitted": [
            dict(page=i, item=f"p{i}", source_digest="1" * 64) for i in range(1, 361)
        ],
        "completions": [
            dict(
                seconds=i if i < 10 else 2 * HOUR + i - 10,
                page=i + 1,
                item=f"p{i + 1}",
                task=f"t{i}",
                receipt=f"team:{i + 1}",
            )
            for i in range(17)
        ],
        "usage": [],
        "database": [],
    }


class OcrTrial(unittest.TestCase):
    def test_inclusive_threshold_and_half_open_hours_count_each_receipt_once(self):
        trial = fixture()
        trial["completions"][:0] = [
            dict(trial["completions"][0], seconds=2 * HOUR + 20),
            dict(seconds=HOUR, page=100, item="p100", task="t100", receipt="team:100"),
            dict(seconds=END, page=101, item="p101", task="t101"),
        ]
        report = summarize(trial)
        self.assertEqual(report["status"], "pass")
        self.assertEqual([row["completed"] for row in report["hours"]], [10, 1, 7])
        self.assertIsNone(report["hours"][0]["database"])
        trial["completions"].pop()
        self.assertEqual(summarize(trial)["status"], "fail")

    def test_attempt_replay_and_unknown_are_distinct_from_new_input(self):
        trial = fixture()
        first = dict(
            seconds=1,
            attempt_id="a",
            outcome="completed",
            input_tokens=100,
            cache_read_tokens=0,
            run_id="r",
            purpose="main",
            cache_diagnostic={"cause": "initial"},
        )
        second = dict(
            first,
            seconds=HOUR,
            attempt_id="b",
            input_tokens=200,
            cache_read_tokens=150,
            cache_diagnostic=dict(
                previous="a", previous_input_tokens=100, cause="new_input"
            ),
        )
        trial["usage"] = [
            first,
            first,
            second,
            dict(
                second,
                seconds=2 * HOUR,
                attempt_id="c",
                outcome="unknown",
                cache_read_tokens=None,
                input_tokens=None,
                cache_diagnostic=None,
            ),
        ]
        result = summarize(trial)
        self.assertEqual(result["hours"][0]["provider"]["measured"], 1)
        self.assertEqual(result["hours"][1]["provider"]["input_cache_ratio"], 0.75)
        self.assertEqual(
            result["hours"][1]["provider"]["cache"]["previous_input"]["rate"], 1
        )
        self.assertIsNone(result["provider"]["cache"]["hit"]["rate"])
        self.assertEqual(result["provider"]["missing_diagnostics"], 1)
        self.assertEqual(result["provider"]["outcomes"], {"completed": 2, "unknown": 1})
        trial["usage"].append(dict(first, input_tokens=90))
        with self.assertRaises(ValueError):
            summarize(trial)

    def test_an_interrupted_or_exhausted_trial_cannot_pass(self):
        for change in [
            {"interruptions": ["provider unavailable"]},
            {"exhausted": True},
            {"concurrency": 4},
            {"covered_seconds": END - 1},
            {"completions": []},
            {"page_count": 17, "submitted": fixture()["submitted"][:17]},
        ]:
            with self.subTest(change=change):
                self.assertEqual(
                    summarize(fixture() | change)["status"], "inconclusive"
                )

    def test_partial_or_unverifiable_enrollment_cannot_pass(self):
        trial = fixture()
        rows = trial.pop("submitted")
        for change in [
            {},
            {"submitted": rows[:17]},
            {"submitted": rows[:-1] + [dict(rows[-1], source_digest=None)]},
            {"submitted": rows[:-1] + [dict(rows[-1], page=None)]},
        ]:
            self.assertEqual(summarize(trial | change)["status"], "inconclusive")

    def test_duplicate_or_incorrect_requests_are_safety_violations(self):
        for change in [
            {"item": "p2"},
            {"page": 2},
            {"page": 361},
            {"source_digest": "2" * 64},
            {"item": "not-the-completed-item"},
        ]:
            with self.subTest(change=change):
                trial = fixture()
                trial["submitted"][0].update(change)
                self.assertEqual(summarize(trial)["status"], "fail")
        trial = fixture()
        trial["submitted"].append(trial["submitted"][0])
        self.assertEqual(summarize(trial)["status"], "fail")

    def test_settlement_identity_distinguishes_a_reread_from_a_second_commit(self):
        trial = fixture()
        first = trial["completions"][0]
        trial["completions"].append(dict(first, seconds=2 * HOUR))
        report = summarize(trial)
        self.assertEqual(report["status"], "pass")
        self.assertEqual(report["hours"][2]["completed"], 7)

        trial["completions"][-1]["receipt"] = "team:19"
        self.assertEqual(summarize(trial)["status"], "fail")
        trial["completions"].pop()
        trial["completions"][1]["receipt"] = first["receipt"]
        self.assertEqual(summarize(trial)["status"], "fail")

    def test_unverified_settlements_preserve_the_ratio_without_certifying_it(self):
        for missing in (1, 17):
            with self.subTest(missing=missing):
                trial = fixture()
                for row in trial["completions"][:missing]:
                    del row["receipt"]
                trial["completions"].append(dict(trial["completions"][0]))
                report = summarize(trial)
                self.assertEqual(report["hour3_over_hour1"], 0.7)
                self.assertEqual(report["status"], "inconclusive")
                trial["violations"].append("double publication")
                self.assertEqual(summarize(trial)["status"], "fail")

    def test_a_legacy_read_cannot_hide_or_invent_a_second_receipt(self):
        trial = fixture()
        first = trial["completions"][0]
        trial["completions"].append(dict(first, seconds=HOUR, receipt=None))
        self.assertEqual(summarize(trial)["status"], "inconclusive")
        trial["completions"].append(dict(first, seconds=2 * HOUR, receipt="team:99"))
        self.assertEqual(summarize(trial)["status"], "fail")

    def test_a_correctness_violation_always_fails_even_if_never_completed(self):
        trial = fixture() | {"covered_seconds": HOUR}
        trial["completions"].append(
            dict(seconds=20, page=1, item="again", task="other")
        )
        self.assertEqual(summarize(trial)["status"], "fail")
        trial.update(completions=[], violations=["duplicate publication"])
        self.assertEqual(summarize(trial)["status"], "fail")

    def test_cache_hit_rates_use_interval_deltas_and_measured_input_only(self):
        start = dict(
            database="trial",
            postmaster_start=1,
            stats_reset=None,
            blks_hit=200,
            blks_read=200,
            deadlocks=3,
        )
        end = dict(start, blks_hit=290, blks_read=210, deadlocks=4)
        delta = database_delta(start, end)
        self.assertEqual(delta["buffer_hit_ratio"], 0.9)
        self.assertEqual(delta["deadlocks"], 1)
        for key in ("postmaster_start", "database", "stats_reset", "blks_read"):
            with self.subTest(key=key):
                self.assertIsNone(database_delta(start, end | {key: 2}))
        self.assertIsNone(database_delta(start, start)["buffer_hit_ratio"])
        measured = dict(outcome="completed", input_tokens=10, cache_read_tokens=10)
        usage = provider_stats(
            [
                measured,
                dict(measured, input_tokens=90, cache_read_tokens=0),
                dict(measured, input_tokens=100, cache_read_tokens=None),
                dict(measured, cache_read_tokens=11),
                dict(measured, outcome="unknown"),
            ]
        )
        self.assertEqual(usage["input_cache_ratio"], 0.1)
        self.assertEqual((usage["measured"], usage["invalid"]), (2, 1))
        self.assertIsNone(
            provider_stats([{"outcome": "rejected"}])["input_cache_ratio"]
        )


class Campaign(unittest.TestCase):
    def test_same_root_receipts_drive_bytes_and_validation_are_all_required(self):
        from hashlib import sha256
        from pathlib import Path
        from tempfile import TemporaryDirectory
        from ocr_transaction_trial import campaign

        with TemporaryDirectory() as temp:
            drive = Path(temp)
            source, ocr, skill = b"pdf", b"one\ntwo", b"# SKILL"
            for path, data in zip(("book", "pages", "SKILL.md"), (source, ocr, skill)):
                (drive / path).write_bytes(data)

            def digest(data):
                return sha256(data).hexdigest()

            item = dict(
                root="r", item="i", task="t", receipt="journal:1", outcome="completed"
            )
            page = dict(
                item,
                book="book",
                kind="ocr",
                path="pages",
                sha256=digest(ocr),
                first=1,
                last=2,
            )
            release = dict(
                item, book="book", kind="skill", path="SKILL.md", sha256=digest(skill)
            )
            usage = dict(
                root="r",
                run_id="a",
                purpose="main",
                model_id="reader",
                attempt_id="1",
                outcome="completed",
                input_tokens=120,
                cache_read_tokens=0,
                cache_diagnostic={"cause": "initial"},
            )
            trial = dict(
                sha="a" * 40,
                roots=["r"],
                items=["i"],
                settlements=[item, item],
                books=[dict(path="book", sha256=digest(source), pages=2)],
                publications=[page, release],
                validated_skills=[digest(skill)],
                attempts=["1"],
                usage=[usage, usage],
            )

            def check(**changes):
                return campaign(trial | changes, drive, expected=(1, 2))

            self.assertEqual(check()["status"], "pass")
            self.assertEqual(check()["verified_pages"], 2)
            self.assertEqual(check()["provider"]["measured"], 1)
            for change in [
                dict(roots=["r", "r"]),
                dict(usage=[]),
                dict(validated_skills=[]),
                dict(usage=[dict(usage, outcome="dispatched")]),
                dict(usage=[dict(usage, root="other")]),
                dict(settlements=[item, dict(item, receipt="journal:2")]),
                dict(publications=[dict(page, last=1), release]),
                dict(publications=[page, page, release]),
                dict(publications=[dict(page, task="other"), release]),
                dict(publications=[dict(page, path="../pages"), release]),
            ]:
                with self.subTest(change=change):
                    self.assertNotEqual(check(**change)["status"], "pass")
            (drive / "pages").write_bytes(b"replacement")
            self.assertNotEqual(check()["status"], "pass")


class ReaderTrial(unittest.TestCase):
    def test_page_calls_and_a_completed_item_do_not_prove_transcription(self):
        import json
        import subprocess
        import sys
        from hashlib import sha256
        from pathlib import Path
        from tempfile import TemporaryDirectory

        with TemporaryDirectory() as temp:
            output = Path(temp) / "pages.txt"
            export = Path(temp) / "reader.json"
            script = Path(__file__).with_name("ocr_transaction_trial.py")
            output.write_bytes(b"".join(f"page {p}\n".encode() for p in range(11, 41)))
            scope = dict(run="r", item="i", source_digest="b" * 64)
            reads = [dict(scope, call=str(p), page=p) for p in range(11, 41)]
            verdicts = [dict(page=p, verified=True) for p in range(11, 41)]
            review = dict(
                scope,
                sha256=sha256(output.read_bytes()).hexdigest(),
                pages=verdicts,
                reread_loop=False,
            )
            trial = dict(
                scope,
                sha="a" * 40,
                model="gpt-6-luna",
                outcome="completed",
                receipt="journal:1",
                review=review,
                reads=reads,
            )

            def check(code, **changes):
                export.write_text(json.dumps(trial | changes))
                result = subprocess.run(
                    [sys.executable, script, export, "--reader", output],
                    text=True,
                    capture_output=True,
                )
                self.assertEqual(
                    result.returncode, code, result.stderr or result.stdout
                )
                return json.loads(result.stdout)

            self.assertEqual(check(0, reads=reads + [reads[0]])["rereads"], 0)
            self.assertEqual(
                check(0, reads=reads + [dict(reads[0], call="again")])["rereads"], 1
            )
            # The original reader read 30 pages but left 26 unverified.
            partial = [dict(v, verified=i >= 26) for i, v in enumerate(verdicts)]
            self.assertEqual(
                check(1, review=dict(review, pages=partial))["verified_pages"], 4
            )
            self.assertEqual(
                check(1, reads=reads[:2])["unread_pages"], list(range(13, 41))
            )
            check(1, review=dict(review, reread_loop=True))
            check(1, reads=reads + [dict(reads[0], run="other")])
            check(1, reads=reads + [dict(reads[0], page=12)])
            check(1, review=dict(review, pages=verdicts[:-1] + [verdicts[0]]))
            check(2, review=dict(review, reread_loop=None))
            check(2, outcome="running", receipt=None, reads=reads[:2])
            output.write_text("a different publication")
            check(1)


if __name__ == "__main__":
    unittest.main()
