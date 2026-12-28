import {
  type Direction,
  evaluatePace,
  resolvePeriodBounds,
} from "../domain/logic.ts";
import { assertEquals } from "./support/harness.ts";

Deno.test(
  "pace evaluation handles normal, lower-is-better, cumulative no-deadline, and latest-value rules",
  () => {
    // Dec 16 12:00 UTC in 31-day December -> elapsed share = 15.5 / 31 = 0.5
    const midMonth = new Date("2026-12-16T12:00:00Z");

    // Higher is better: expected = 100 * 0.5 = 50. 40 is exactly 20% behind -> alert!
    const behind = evaluatePace({
      target: 100,
      current: 40,
      direction: "higher_is_better",
      period: "month",
      aggregation: "sum",
      now: midMonth,
    });
    assertEquals(behind.status, "behind_pace");

    // 41 is 18% behind -> on track
    const onTrack = evaluatePace({
      target: 100,
      current: 41,
      direction: "higher_is_better",
      period: "month",
      aggregation: "sum",
      now: midMonth,
    });
    assertEquals(onTrack.status, "on_track");

    // Custom threshold 0.1 (10%): 41 is 18% behind -> alert!
    const customThreshold = evaluatePace({
      target: 100,
      current: 41,
      direction: "higher_is_better",
      period: "month",
      aggregation: "sum",
      now: midMonth,
      threshold: 0.1,
    });
    assertEquals(customThreshold.status, "behind_pace");

    // Lower is better: expected = 50. 60 is exactly 20% over -> alert!
    const over = evaluatePace({
      target: 50,
      current: 60,
      direction: "lower_is_better",
      period: "month",
      aggregation: "sum",
      now: new Date("2026-12-31T23:59:59.999Z"),
    });
    assertEquals(over.status, "over_pace");

    // Cumulative without deadline -> skipped!
    const cumulativeNoDeadline = evaluatePace({
      target: 100,
      current: 1,
      direction: "higher_is_better",
      period: "cumulative",
      aggregation: "sum",
      deadline: null,
      now: midMonth,
    });
    assertEquals(cumulativeNoDeadline.status, "not_applicable");
    assertEquals(cumulativeNoDeadline.reason, "no_deadline");

    // Latest-value compares directly against target (no elapsed share)
    const latestBehind = evaluatePace({
      target: 100,
      current: 80,
      direction: "higher_is_better",
      period: "month",
      aggregation: "latest",
      now: midMonth,
    });
    assertEquals(latestBehind.status, "behind_pace");

    const latestLowerOver = evaluatePace({
      target: 100,
      current: 120,
      direction: "lower_is_better",
      period: "month",
      aggregation: "latest",
      now: midMonth,
    });
    assertEquals(latestLowerOver.status, "over_pace");

    // A total below a target of zero is off pace as a latest value is.
    for (const aggregation of ["sum", "latest"] as const) {
      const ofZero = (current: number, direction: Direction) =>
        evaluatePace({
          target: 0,
          current,
          direction,
          period: "month",
          aggregation,
          now: midMonth,
        }).status;
      assertEquals(ofZero(-10, "higher_is_better"), "behind_pace");
      assertEquals(ofZero(10, "higher_is_better"), "on_track");
      assertEquals(ofZero(10, "lower_is_better"), "over_pace");
      assertEquals(ofZero(-10, "lower_is_better"), "on_track");
    }

    // An average does not add up either: half the month does not halve it.
    const average = (current: number) =>
      evaluatePace({
        target: 2,
        current,
        direction: "lower_is_better",
        period: "month",
        aggregation: "average",
        now: midMonth,
      });
    assertEquals(average(1.9).status, "on_track");
    assertEquals(average(2.55).status, "over_pace");
    assertEquals(average(2.55).deltaRatio, 0.275);
  },
);

Deno.test(
  "resolvePeriodBounds computes week/month/quarter bounds in non-UTC time zones",
  () => {
    // 2026-11-30T16:00:00Z is 2026-12-01 01:00:00 Tuesday in Asia/Tokyo (UTC+9).
    const tokyoDecStart = new Date("2026-11-30T16:00:00Z");

    const month = resolvePeriodBounds(
      "month",
      tokyoDecStart,
      null,
      null,
      "Asia/Tokyo",
    );
    assertEquals(month.start?.toISOString(), "2026-11-30T15:00:00.000Z");
    assertEquals(month.end?.toISOString(), "2026-12-31T15:00:00.000Z");

    const week = resolvePeriodBounds(
      "week",
      tokyoDecStart,
      null,
      null,
      "Asia/Tokyo",
    );
    // Monday 2026-11-30 00:00 JST .. Monday 2026-12-07 00:00 JST
    assertEquals(week.start?.toISOString(), "2026-11-29T15:00:00.000Z");
    assertEquals(week.end?.toISOString(), "2026-12-06T15:00:00.000Z");

    const quarter = resolvePeriodBounds(
      "quarter",
      tokyoDecStart,
      null,
      null,
      "Asia/Tokyo",
    );
    // Q4: 2026-10-01 00:00 JST .. 2027-01-01 00:00 JST
    assertEquals(quarter.start?.toISOString(), "2026-09-30T15:00:00.000Z");
    assertEquals(quarter.end?.toISOString(), "2026-12-31T15:00:00.000Z");

    // In UTC, the same instant is still November 2026.
    const utcMonth = resolvePeriodBounds(
      "month",
      tokyoDecStart,
      null,
      null,
      "UTC",
    );
    assertEquals(utcMonth.start?.toISOString(), "2026-11-01T00:00:00.000Z");
    assertEquals(utcMonth.end?.toISOString(), "2026-12-01T00:00:00.000Z");

    // America/New_York across DST spring-forward (2026-03-08 EST -> EDT).
    const nyMarch = new Date("2026-03-10T03:00:00Z"); // 2026-03-09 23:00 EDT
    const nyWeek = resolvePeriodBounds(
      "week",
      nyMarch,
      null,
      null,
      "America/New_York",
    );
    assertEquals(nyWeek.start?.toISOString(), "2026-03-09T04:00:00.000Z");
    assertEquals(nyWeek.end?.toISOString(), "2026-03-16T04:00:00.000Z");
  },
);
