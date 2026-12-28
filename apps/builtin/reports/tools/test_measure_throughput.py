#!/usr/bin/env python3
"""Unit tests of the measurement tool's own rules (#1868 d2, d10-d13).

`measure_tool_test.ts` runs the shipped file against the App API as a whole.

    PYTHONPATH=runner/sdk/python python3 -m unittest discover -s apps/builtin/reports/tools
"""

from __future__ import annotations

import pathlib
import sys
import unittest
from datetime import datetime, timezone
from typing import Any
from zoneinfo import ZoneInfo

REPO = pathlib.Path(__file__).resolve().parents[4]
sys.path[:0] = [str(REPO / "runner" / "sdk" / "python"), str(pathlib.Path(__file__).parent)]

import measure_throughput as tool  # noqa: E402

REPORTS_ID = "ea37ac93-5a79-47c3-8b5e-7e1791c13443"


def utc(*parts: int) -> datetime:
    return datetime(*parts, tzinfo=timezone.utc)


def indicator(**data: Any) -> dict[str, Any]:
    return {
        "createdAt": "2026-10-15T00:00:00.000Z",
        "data": {"period": "month", "timeZone": "UTC", **data},
    }


def version(number: int, kind: str, fields: list[str], **provenance: Any) -> dict[str, Any]:
    return {
        "version": number,
        "changeKind": kind,
        "changedFields": fields,
        "provenance": {"changedBy": "bob", **provenance},
    }


class PeriodTest(unittest.TestCase):
    def test_periods_start_in_the_indicators_own_time_zone(self) -> None:
        tokyo = ZoneInfo("Asia/Tokyo")
        # Already January in Tokyo, a Friday.
        at = utc(2026, 12, 31, 16)
        for period, expected in (
            ("week", utc(2026, 12, 27, 15)),
            ("month", utc(2026, 12, 31, 15)),
            ("quarter", utc(2026, 12, 31, 15)),
        ):
            with self.subTest(period=period):
                self.assertEqual(tool.period_start(period, at, tokyo), expected)
        self.assertIsNone(tool.period_start("cumulative", at, tokyo))

    def test_every_period_is_followed_by_the_next_one(self) -> None:
        zone = ZoneInfo("Europe/London")
        for period, starts in (
            ("week", [(2027, 3, 22), (2027, 3, 29)]),
            ("month", [(2028, 1, 1), (2028, 2, 1), (2028, 3, 1)]),
            ("quarter", [(2026, 10, 1), (2027, 1, 1), (2027, 4, 1)]),
        ):
            for start, following in zip(starts, starts[1:]):
                with self.subTest(period=period, start=start):
                    self.assertEqual(
                        tool.next_period_start(period, datetime(*start, tzinfo=zone), zone),
                        datetime(*following, tzinfo=zone),
                    )


class WindowTest(unittest.TestCase):
    def test_the_first_run_counts_the_current_period(self) -> None:
        now = utc(2026, 12, 16, 3)
        [window] = tool.windows(indicator(), None, now)
        self.assertEqual((window.since, window.until), (utc(2026, 12, 1), now + tool.TICK))
        self.assertEqual(window.measured_at, now)

    def test_windows_meet_without_a_gap_or_an_overlap(self) -> None:
        last = utc(2026, 10, 20, 3)
        now = utc(2026, 12, 1, 3)
        found = tool.windows(indicator(), last, now)
        self.assertEqual([w.start for w in found], [utc(2026, 10, 1), utc(2026, 11, 1), utc(2026, 12, 1)])
        self.assertEqual(found[0].since, last + tool.TICK)
        for before, after in zip(found, found[1:]):
            self.assertEqual(before.until, after.since)
            # A closing value still belongs to the period it closes.
            self.assertLess(before.measured_at, before.until)
            self.assertGreaterEqual(before.measured_at, before.start)

    def test_a_cumulative_indicator_counts_from_its_creation(self) -> None:
        now = utc(2026, 12, 16, 3)
        [first] = tool.windows(indicator(period="cumulative"), None, now)
        self.assertEqual(first.since, utc(2026, 10, 15))
        [later] = tool.windows(indicator(period="cumulative"), utc(2026, 12, 1), now)
        self.assertEqual((later.start, later.since), (utc(2026, 10, 15), utc(2026, 12, 1) + tool.TICK))

    def test_a_cumulative_indicator_closes_at_its_deadline(self) -> None:
        deadline = utc(2026, 12, 16)
        kgi = indicator(period="cumulative", deadline="2026-12-16T00:00:00.000Z")
        before, after = utc(2026, 12, 15, 3), utc(2026, 12, 16, 3)
        [open_window] = tool.windows(kgi, None, before)
        self.assertEqual(open_window.measured_at, before)
        [last] = tool.windows(kgi, before, after)
        self.assertEqual((last.since, last.until), (before + tool.TICK, deadline + tool.TICK))
        self.assertEqual(last.measured_at, deadline)
        self.assertEqual(tool.windows(kgi, deadline, after), [])

    def test_an_unknown_time_zone_cannot_be_measured(self) -> None:
        with self.assertRaises(tool.Unmeasurable):
            tool.windows(indicator(timeZone="Mars/Olympus"), None, utc(2026, 12, 16))


class ProvenanceTest(unittest.TestCase):
    def test_a_field_belongs_to_the_version_that_last_changed_it(self) -> None:
        history = [
            version(3, "UPDATED", ["note"], changedBy="dave"),
            version(2, "UPDATED", ["measuredAt"], changedBy="erin"),
            version(1, "INSERTED", ["measuredAt", "value"]),
        ]
        self.assertEqual(tool.field_provenance(history, "measuredAt")["changedBy"], "erin")
        self.assertEqual(tool.field_provenance(history, "value")["changedBy"], "bob")

    def test_a_gap_in_the_history_proves_nothing(self) -> None:
        history = [version(3, "UPDATED", ["note"]), version(1, "INSERTED", ["value"])]
        self.assertEqual(tool.field_provenance(history, "value"), {})
        self.assertEqual(tool.field_provenance([], "value"), {})

    def test_only_a_person_using_reports_writes_for_reports(self) -> None:
        self.assertEqual(tool.builtin_version_id("aidash.reports@1.0.0"), REPORTS_ID)
        for expected, provenance in (
            (True, {"changedBy": "bob", "appVersionId": REPORTS_ID}),
            (False, {"changedBy": "bob"}),
            (False, {"changedBy": "bob", "appVersionId": "another-app"}),
            (False, {"changedBy": "bob", "appVersionId": REPORTS_ID, "runId": "r"}),
            (False, {"changedBy": "bob", "appVersionId": REPORTS_ID, "scriptToolVersion": "x@1"}),
            (False, {}),
        ):
            with self.subTest(provenance=provenance):
                self.assertIs(tool.written_by_reports(provenance), expected)


class NamedToolTest(unittest.TestCase):
    def test_a_tool_counts_only_while_the_indicator_names_it(self) -> None:
        def row(number: int, day: int, tool_name: str, **by: Any) -> dict[str, Any]:
            kind = "INSERTED" if number == 1 else "UPDATED"
            found = version(number, kind, ["scriptToolVersion"], changedAt=f"2026-12-{day:02}T00:00:00Z", **by)
            return {**found, "data": {"scriptToolVersion": tool_name}}

        reports = {"appVersionId": REPORTS_ID}
        history = [row(3, 9, "c@1"), row(2, 5, "b@1", **reports), row(1, 1, "a@1", **reports)]
        for expected, kind, name, day in (
            (True, "kgi", "a@1", 2),
            (False, "kgi", "a@1", 6),
            (True, "kgi", "b@1", 6),
            (False, "kgi", "b@1", 2),
            # Named outside Reports: a proposal for a KPI, nothing for a KGI.
            (False, "kgi", "c@1", 10),
            (True, "kpi", "c@1", 10),
        ):
            with self.subTest(kind=kind, name=name, day=day):
                self.assertIs(tool.named_tool(kind, history, name, utc(2026, 12, day)), expected)
        self.assertFalse(tool.named_tool("kpi", history, "a@1", utc(2026, 11, 30)))


class PagingTest(unittest.TestCase):
    def test_a_list_that_changed_while_it_was_read_is_read_again(self) -> None:
        reads = iter([([{"id": "a"}], 2), ([{"id": "a"}], 2), ([{"id": "a"}, {"id": "b"}], 2)])
        self.assertEqual(tool.read_all(lambda _: next(reads)), [{"id": "a"}, {"id": "b"}])

    def test_a_list_that_never_settles_is_a_failure(self) -> None:
        with self.assertRaises(tool.Unmeasurable):
            tool.read_all(lambda _: ([{"id": "a"}], 2))


class InputTest(unittest.TestCase):
    def test_incomplete_input_is_refused_before_anything_is_read(self) -> None:
        good = {"node": "eng", "indicator_id": "k", "indicator_kind": "kgi"}
        for payload in (
            None,
            [],
            {**good, "node": ""},
            {**good, "indicator_id": None},
            {**good, "indicator_kind": "budget"},
        ):
            with self.subTest(payload=payload), self.assertRaises(tool.Refused):
                tool.measure(payload, client=None, now=utc(2026, 12, 16))


class ExpireTest(unittest.TestCase):
    def test_expire_preserves_protected_cumulative_measurements(self) -> None:
        batches: list[list[dict[str, object]]] = []

        class FakeCollection:
            retention_days = 30

            def batch(self, ops: list[dict[str, object]]) -> None:
                batches.append(ops)

        old_at = "2026-01-01T00:00:00.000Z"
        existing = [
            {"id": "cum-1", "version": 1, "createdAt": old_at, "data": {"indicatorId": "k-cum", "measuredAt": old_at}},
            {"id": "mon-1", "version": 2, "createdAt": old_at, "data": {"indicatorId": "k-mon", "measuredAt": old_at}},
        ]
        tool.expire(FakeCollection(), existing, utc(2026, 12, 16), {"k-cum"})
        self.assertEqual(batches, [[{"op": "delete", "id": "mon-1", "expected_version": 2}]])

    def test_expire_preserves_current_quarter_contributions(self) -> None:
        batches: list[list[dict[str, object]]] = []

        class FakeCollection:
            retention_days = 30

            def batch(self, ops: list[dict[str, object]]) -> None:
                batches.append(ops)

        existing = [
            {
                "id": "q-prev",
                "version": 1,
                "createdAt": "2026-09-15T00:00:00.000Z",
                "data": {"indicatorId": "k-q", "measuredAt": "2026-09-15T00:00:00.000Z"},
            },
            {
                "id": "q-oct",
                "version": 1,
                "createdAt": "2026-10-20T00:00:00.000Z",
                "data": {"indicatorId": "k-q", "measuredAt": "2026-10-20T00:00:00.000Z"},
            },
            {
                "id": "q-dec",
                "version": 1,
                "createdAt": "2026-12-16T00:00:00.000Z",
                "data": {"indicatorId": "k-q", "measuredAt": "2026-12-16T00:00:00.000Z"},
            },
        ]
        keep_from = {"k-q": utc(2026, 10, 1)}
        tool.expire(FakeCollection(), existing, utc(2026, 12, 16), keep_from)
        self.assertEqual(batches, [[{"op": "delete", "id": "q-prev", "expected_version": 1}]])


if __name__ == "__main__":
    unittest.main()
