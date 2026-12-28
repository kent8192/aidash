#!/usr/bin/env python3
"""Bundled throughput measurement Script tool (aidash.reports.measure-throughput@1.0.0).

Counts completed Tasks for one KGI or KPI and writes the measurement Record
itself, through the App API and with its caller's own authority (#1868 d10-d13).
Aidash records this tool's version on the write; that, and never a field of the
Record, is what lets a value count for a KGI.

Input (stdin):  {"node", "indicator_id", "indicator_kind": "kgi" | "kpi"}
Output (stdout): []. The Record is the only place its outcome goes: a Data Flow
is approved for that Collection, not for the script or person that called.

Standard library and the Aidash SDK only; no model, no shell.
"""

from __future__ import annotations

import hashlib
import itertools
import json
import sys
import uuid
from datetime import datetime, timedelta, timezone
from typing import Any, Callable, Iterable, Iterator, NamedTuple
from zoneinfo import ZoneInfo, ZoneInfoNotFoundError

from aidash import data as aidash_data
from aidash.client import AidashError, AppClient, get_client
from aidash.me import me

TOOL_VERSION = "aidash.reports.measure-throughput@1.0.0"
# Reports releases whose writes count as the app's own (`history.ts`).
REPORTS_RELEASES = ("aidash.reports@1.0.0",)
MARKER_RECORD_KIND = "aidash.reports.collection"
# The Record that every measurement of one indicator changes (`collections.ts`).
MEASURING_RECORD_KIND = "aidash.reports.measuring"
MEASUREMENT_FIELDS = ("indicatorId", "value", "status", "measuredAt")
MIN_INTERVAL = timedelta(minutes=15)
CLOCK_SKEW = timedelta(minutes=1)
TICK = timedelta(microseconds=1)
PAGE = 1000
VERSION_PAGE = 100
PAGING_ATTEMPTS = 3
WRITE_ATTEMPTS = 5
# Another run wrote first, or somebody deleted the turn meanwhile.
COLLISIONS = frozenset({"DUPLICATE_KEY", "VERSION_CONFLICT", "NOT_FOUND"})
DELETE_BATCH = 200

records = aidash_data.records


class Refused(Exception):
    """This measurement must not run at all, so no Record is written."""


class Unmeasurable(Exception):
    """The measurement ran and failed; the reason goes into the Record."""


def builtin_version_id(release: str) -> str:
    """The App Version id Aidash derives for a built-in release."""
    raw = bytearray(hashlib.sha256(f"aidash:builtin:{release}".encode()).digest()[:16])
    raw[6] = (raw[6] & 0x0F) | 0x40
    raw[8] = (raw[8] & 0x3F) | 0x80
    return str(uuid.UUID(bytes=bytes(raw)))


REPORTS_VERSION_IDS = frozenset(builtin_version_id(r) for r in REPORTS_RELEASES)


def parse_time(raw: str) -> datetime:
    at = datetime.fromisoformat(raw.strip().replace("Z", "+00:00"))
    return at if at.tzinfo else at.replace(tzinfo=timezone.utc)


def to_millisecond(at: datetime) -> datetime:
    return at.replace(microsecond=at.microsecond // 1000 * 1000)


def is_time(raw: Any) -> bool:
    try:
        parse_time(raw)
    except (AttributeError, TypeError, ValueError):
        return False
    return True


def format_time(at: datetime) -> str:
    text = at.astimezone(timezone.utc).isoformat(timespec="milliseconds")
    return text.replace("+00:00", "Z")


def text_equals(field: str, value: str) -> dict[str, Any]:
    return {"condition": {"field": field, "value_type": "text", "op": "exact", "value": value}}


def read_all(fetch: Callable[[int], tuple[list[dict[str, Any]], int]]) -> list[dict[str, Any]]:
    """Reads every page, and again from the start when the list changed meanwhile."""
    for _ in range(PAGING_ATTEMPTS):
        found: dict[str, dict[str, Any]] = {}
        offset = 0
        while True:
            items, total = fetch(offset)
            found.update((item["id"], item) for item in items)
            offset += len(items)
            if offset >= total or not items:
                break
        if len(found) == total:
            return list(found.values())
    raise Unmeasurable("the data kept changing while it was read")


class Collection:
    """A Collection that Reports owns, addressed by its ID and never by name."""

    def __init__(self, client: AppClient, node: str, collection_id: str, retention_days: int | None):
        self.client = client
        self.node = node
        self.id = collection_id
        self.retention_days = retention_days

    def query(self, filter: dict[str, Any] | None = None) -> list[dict[str, Any]]:
        def fetch(offset: int) -> tuple[list[dict[str, Any]], int]:
            page = records.query(
                collection_id=self.id,
                node=self.node,
                filter=filter,
                limit=PAGE,
                offset=offset,
                client=self.client,
            )
            return page["records"], page["total"]

        return read_all(fetch)

    def get(self, record_id: str) -> dict[str, Any] | None:
        return records.get(None, record_id, collection_id=self.id, node=self.node, client=self.client)

    def history(self, record_id: str) -> Iterator[dict[str, Any]]:
        """The kept versions of one Record, newest first."""
        offset = 0
        while True:
            page = records.versions(
                None,
                record_id,
                collection_id=self.id,
                node=self.node,
                limit=VERSION_PAGE,
                offset=offset,
                client=self.client,
            )
            yield from page
            if len(page) < VERSION_PAGE:
                return
            offset += len(page)

    def batch(self, operations: list[dict[str, Any]]) -> None:
        records.batch(None, operations, collection_id=self.id, node=self.node, client=self.client)


def field_provenance(history: Iterable[dict[str, Any]], field: str) -> dict[str, Any]:
    """Who wrote the current value of `field`: a merge patch keeps the others."""
    expected: int | None = None
    for row in history:
        if expected is not None and row["version"] != expected:
            break
        kind = row["changeKind"].lower()
        if kind == "inserted" or (kind == "updated" and field in row["changedFields"]):
            return row.get("provenance") or {}
        expected = row["version"] - 1
    return {}


def written_by_reports(provenance: dict[str, Any]) -> bool:
    return (
        bool(provenance.get("changedBy"))
        and not provenance.get("runId")
        and not provenance.get("scriptToolVersion")
        and str(provenance.get("appVersionId") or "").lower() in REPORTS_VERSION_IDS
    )


def own_collection(client: AppClient, node: str, kind: str) -> Collection:
    listed = client.graphql(
        "query Reports_collections($node: String!) { collections(node: $node) { id name retentionDays } }",
        {"node": node},
    )["collections"]
    for entry in listed:
        if entry["name"] != kind:
            continue
        collection = Collection(client, node, entry["id"], entry["retentionDays"])
        for marker in collection.query(text_equals("recordKind", MARKER_RECORD_KIND)):
            if marker["data"].get("collectionId") != entry["id"]:
                continue
            if marker["data"].get("collectionKind") != kind:
                continue
            history = list(collection.history(marker["id"]))
            if all(
                written_by_reports(field_provenance(history, field))
                for field in ("recordKind", "collectionKind", "collectionId")
            ):
                return collection
        raise Refused(f'The "{kind}" Collection of {node} is not Reports\' own.')
    raise Refused(f"Reports is not set up in {node}: it has no {kind} Collection.")


def read_kind(client: AppClient, kind: str, selection: str, *, node: str) -> list[dict[str, Any]]:
    """Every item of an Aidash data kind of `node` in the caller's view."""
    query = (
        f"query Reports_{kind}($node: String!, $limit: Int, $offset: Int) {{ "
        f"{kind}(node: $node, limit: $limit, offset: $offset, "
        'sort: [{ field: "id", valueType: TEXT, direction: ASC }]) '
        f"{{ items {{ {selection} }} total }} }}"
    )

    def fetch(offset: int) -> tuple[list[dict[str, Any]], int]:
        page = client.graphql(query, {"node": node, "limit": PAGE, "offset": offset})[kind]
        return page["items"], page["total"]

    return read_all(fetch)


def has_left(client: AppClient, subject: str, node: str) -> bool:
    offset = 0
    while True:
        members = client.graphql(
            "query Reports_people($limit: Int, $offset: Int) { people(limit: $limit, offset: $offset) "
            "{ members { subject nodeRoles } } }",
            {"limit": PAGE, "offset": offset},
        )["people"]["members"]
        for member in members:
            if member["subject"] == subject:
                return not (member["nodeRoles"] or {}).get(node)
        if len(members) < PAGE:
            return True
        offset += len(members)


def require_requester(client: AppClient, indicator: dict[str, Any], kind: str, collection: Collection) -> None:
    """A KGI is measured for its setter, a KPI for its Duty's requester (d12)."""
    subject = me(client=client)["subject"]
    data = indicator["data"]
    if kind == "kpi":
        if data.get("status") == "ended":
            raise Refused("The KPI has ended.")
        duties = read_kind(client, "duties", "id requester", node=collection.node)
        duty = next((d for d in duties if d["id"] == data.get("dutyId")), None)
        if duty is None:
            raise Refused("The KPI's Duty is not in this Node, or not in view.")
        if duty["requester"] != subject:
            raise Refused("Only the requester of the KPI's Duty may measure it.")
        return
    history = list(collection.history(indicator["id"]))
    ended = data.get("status") == "ended" or any(
        (row["data"] or {}).get("status") == "ended"
        and written_by_reports(field_provenance(history[at:], "status"))
        for at, row in enumerate(history)
    )
    if ended:
        raise Refused("The KGI has ended.")
    owner = data.get("ownerId") or field_provenance(history, "name").get("changedBy")
    if subject == owner:
        return
    if subject == data.get("successorId") and has_left(client, owner, collection.node):
        return
    raise Refused("Only the KGI's setter, or their successor once they left, may measure it.")


def period_start(period: str, at: datetime, zone: ZoneInfo) -> datetime | None:
    """The start of the calendar period around `at`; None for a cumulative one."""
    local = at.astimezone(zone)
    day = datetime(local.year, local.month, local.day, tzinfo=zone)
    if period == "week":
        monday = day.date() - timedelta(days=day.weekday())
        return datetime(monday.year, monday.month, monday.day, tzinfo=zone)
    if period == "month":
        return day.replace(day=1)
    if period == "quarter":
        return day.replace(month=(day.month - 1) // 3 * 3 + 1, day=1)
    return None


def next_period_start(period: str, start: datetime, zone: ZoneInfo) -> datetime:
    # Far enough into the next period for any length, before the one after it.
    skip = {"week": 10, "month": 45, "quarter": 135}[period]
    following = period_start(period, start + timedelta(days=skip), zone)
    assert following is not None
    return following


class Window(NamedTuple):
    """One value to write. It counts `since <= t < until`, or from `start`."""

    start: datetime
    since: datetime
    until: datetime
    measured_at: datetime


def windows(indicator: dict[str, Any], last_good: datetime | None, now: datetime) -> list[Window]:
    """The windows since the last good measurement.

    A run after midnight on the first of the month first closes the month
    before, so completions since the last run are lost by neither.
    """
    data = indicator["data"]
    try:
        zone = ZoneInfo(data.get("timeZone") or "UTC")
    except (ZoneInfoNotFoundError, ValueError) as err:
        raise Unmeasurable(f"time zone {data.get('timeZone')!r} is not known") from err
    created = parse_time(indicator["createdAt"])
    period = data["period"]
    current = period_start(period, now, zone)
    after_last = last_good + TICK if last_good else None
    if current is None:
        # The Report counts a cumulative value up to its deadline, included.
        end = min(now, to_millisecond(parse_time(data["deadline"]))) if data.get("deadline") else now
        since = after_last or created
        return [Window(created, since, end + TICK, end)] if since <= end else []
    start = period_start(period, last_good, zone) if last_good else current
    assert start is not None
    result: list[Window] = []
    while start < current:
        following = next_period_start(period, start, zone)
        result.append(
            Window(start, max(start, after_last or start), following, following - timedelta(milliseconds=1))
        )
        start = following
    result.append(Window(current, max(current, after_last or current), now + TICK, now))
    return result


TASK_FIELDS = "id node status startedByDuty runsScript completedAt"


def every_task(client: AppClient) -> list[dict[str, Any]]:
    """Every Task of the Tenant. Aidash refuses when one of them stays hidden,
    and does not say which: a smaller number would pass for the whole one."""
    query = (
        "query Reports_every_task($limit: Int, $offset: Int) { "
        "tasks(limit: $limit, offset: $offset, coverage: COMPLETE) "
        f"{{ items {{ {TASK_FIELDS} }} total }} }}"
    )

    def fetch(offset: int) -> tuple[list[dict[str, Any]], int]:
        page = client.graphql(query, {"limit": PAGE, "offset": offset})["tasks"]
        return page["items"], page["total"]

    try:
        return read_all(fetch)
    except AidashError as err:
        if err.code != "UNPROCESSABLE":
            raise
        raise Unmeasurable(
            "the whole Tenant could not be read: whoever set this KGI must be able to read every "
            "Thread, and a Tenant Administrator must have approved this tool for every Node"
        ) from err


def completion_times(client: AppClient, indicator: dict[str, Any], kind: str, node: str) -> list[datetime]:
    """When each Task that counts was completed.

    A Task without a time could belong to any period. Counting without it would
    store a number that is too low and never look at that Task again. A Task that
    only runs a script is no work: this measurement alone would raise the KGI daily.
    """
    data = indicator["data"]
    if kind == "kgi" and data["scope"] == "tenant":
        tasks = every_task(client)
    else:
        tasks = read_kind(client, "tasks", TASK_FIELDS, node=node)

    def counts(task: dict[str, Any]) -> bool:
        if task["runsScript"] or task["status"].lower() != "completed":
            return False
        return kind == "kgi" or task["startedByDuty"] == data["dutyId"]

    counted = [task["completedAt"] for task in tasks if counts(task)]
    if None in counted:
        raise Unmeasurable("some completed Tasks have no completion time yet")
    return [parse_time(at) for at in counted]


def is_measurement(record: dict[str, Any]) -> bool:
    data = record["data"]
    return (
        data.get("recordKind") not in (MARKER_RECORD_KIND, MEASURING_RECORD_KIND)
        and isinstance(data.get("indicatorId"), str)
        and is_time(data.get("measuredAt"))
        and data.get("status", "ok") in ("ok", "failed")
        and (data.get("status") == "failed" or type(data.get("value")) in (int, float))
    )


def tools_of(data: dict[str, Any]) -> set[str]:
    return {data[key] for key in ("scriptToolVersion", "marketplaceVersion") if data.get(key)}


def named_tool(kind: str, history: list[dict[str, Any]], tool: str, at: datetime) -> bool:
    """Whether the indicator, as it stood at `at`, named `tool` (`namedTool` in `logic.ts`)."""
    known = [row for row in history if parse_time(row["provenance"]["changedAt"]) <= at]
    return bool(known) and any(
        (known[0]["data"] or {}).get(field) == tool
        and (kind == "kpi" or written_by_reports(field_provenance(known, field)))
        for field in ("scriptToolVersion", "marketplaceVersion")
    )


def scripted(
    collection: Collection,
    existing: list[dict[str, Any]],
    named: Callable[[str, datetime], bool],
) -> Iterator[dict[str, Any]]:
    """The measurements that count and cover a tool's period, newest first.

    A person may have corrected the number since: the Report counts it still
    (`countsFor`), so its period must not be counted again.
    """
    # Values written together share their creation time.
    def written(record: dict[str, Any]) -> tuple[datetime, datetime]:
        return parse_time(record["createdAt"]), parse_time(record["data"]["measuredAt"])

    for record in sorted(existing, key=written, reverse=True):
        created_at, measured_at = written(record)
        # A time ahead of its own write would hide what finishes until then.
        if record["data"].get("sourceKind") != "script_tool" or measured_at > created_at + CLOCK_SKEW:
            continue
        history = list(collection.history(record["id"]))

        def accepted(field: str, hist: list[dict[str, Any]] = history) -> bool:
            writer = field_provenance(hist, field)
            if tool := writer.get("scriptToolVersion"):
                return named(tool, parse_time(writer["changedAt"]))
            corrected = field in ("value", "status") and writer.get("changedBy") and not writer.get("runId")
            return bool(corrected)

        if all(accepted(field) for field in MEASUREMENT_FIELDS):
            yield record


def protected_periods(
    client: AppClient,
    node: str,
    primary: Collection,
    primary_kind: str,
    now: datetime,
) -> dict[str, datetime | None] | None:
    """Earliest measurement timestamp to keep for each incremental indicator.

    Cumulative incremental indicators map to ``None`` (keep all contributions).
    Calendar-period incremental indicators (week/month/quarter) map to the
    start of the period containing ``now`` so short retention periods never
    drop contributions still counted in the active total. Unknown time zones
    fail closed to ``None``. Returns ``None`` when the sibling indicator
    Collection exists but is not Reports' own.
    """
    collections = [primary]
    other_kind = "kpi" if primary_kind == "kgi" else "kgi"
    try:
        collections.append(own_collection(client, node, other_kind))
    except Refused as err:
        if "has no " not in str(err):
            return None
    protected: dict[str, datetime | None] = {}
    for collection in collections:
        for record in collection.query():
            data = record.get("data") or {}
            if data.get("recordKind") == MARKER_RECORD_KIND:
                continue
            if data.get("aggregation") == "latest":
                continue
            period = data.get("period")
            if period == "cumulative":
                protected[record["id"]] = None
            elif period in ("week", "month", "quarter"):
                try:
                    zone = ZoneInfo(data.get("timeZone") or "UTC")
                except (ZoneInfoNotFoundError, ValueError):
                    protected[record["id"]] = None
                else:
                    protected[record["id"]] = period_start(period, now, zone)
    return protected


def is_protected(
    record: dict[str, Any],
    protected: set[str] | dict[str, datetime | None] | None,
) -> bool:
    if not protected:
        return False
    indicator_id = record["data"].get("indicatorId")
    if indicator_id not in protected:
        return False
    if isinstance(protected, set):
        return True
    keep_from = protected[indicator_id]
    return keep_from is None or parse_time(record["data"]["measuredAt"]) >= keep_from


def expire(
    collection: Collection,
    existing: list[dict[str, Any]],
    now: datetime,
    protected: set[str] | dict[str, datetime | None] | None = None,
) -> None:
    """Soft-deletes measurements past the Collection's own retention period."""
    if not collection.retention_days:
        return
    cutoff = now - timedelta(days=collection.retention_days)
    old = [
        record
        for record in existing
        if not is_protected(record, protected)
        and parse_time(record["data"]["measuredAt"]) < cutoff
        and parse_time(record["createdAt"]) < cutoff
    ]
    for at in range(0, len(old), DELETE_BATCH):
        collection.batch(
            [
                {"op": "delete", "id": record["id"], "expected_version": record["version"]}
                for record in old[at : at + DELETE_BATCH]
            ]
        )


def measure(payload: Any, *, client: AppClient, now: datetime) -> None:
    if not isinstance(payload, dict):
        raise Refused("The input must be a JSON object.")
    # Records keep milliseconds; counting finer would count a Task twice.
    now = to_millisecond(now)
    node, indicator_id, kind = (payload.get(k) for k in ("node", "indicator_id", "indicator_kind"))
    if not (isinstance(node, str) and node and isinstance(indicator_id, str) and indicator_id):
        raise Refused("node and indicator_id are required.")
    if kind not in ("kgi", "kpi"):
        raise Refused("indicator_kind must be kgi or kpi.")

    indicators = own_collection(client, node, kind)
    measurements = own_collection(client, node, "measurement")
    indicator = indicators.get(indicator_id)
    if indicator is None or indicator["data"].get("recordKind") == MARKER_RECORD_KIND:
        raise Refused(f"No {kind.upper()} {indicator_id} in {node}.")
    require_requester(client, indicator, kind, indicators)
    if TOOL_VERSION not in tools_of(indicator["data"]):
        raise Refused(f"The {kind.upper()} is not measured by {TOOL_VERSION}.")

    for _ in range(WRITE_ATTEMPTS):
        turn = turn_of(measurements, indicator_id)
        try:
            measure_once(client, kind, indicator, indicators, measurements, turn, now)
            return
        except AidashError as err:
            if err.code not in COLLISIONS:
                raise
    raise Refused("The measurement kept colliding with others.")


def turn_of(measurements: Collection, indicator_id: str) -> dict[str, Any]:
    """The Record that every measurement of this indicator changes, as it is now.

    Read before anything is counted and changed together with the values, it
    lets one of several runs write. A deleted Record keeps its ID, so each
    deletion leads every run to the same next ID.
    """
    for generation in itertools.count():
        name = f"{TOOL_VERSION}/{indicator_id}/turn/{generation}"
        turn_id = str(uuid.uuid5(uuid.NAMESPACE_URL, name))
        found = measurements.get(turn_id)
        if found is None:
            data = {"recordKind": MEASURING_RECORD_KIND, "measures": indicator_id}
            try:
                measurements.batch([{"op": "insert", "id": turn_id, "data": data}])
            except AidashError as err:
                if err.code != "DUPLICATE_KEY":
                    raise
            found = measurements.get(turn_id)
        if found is not None:
            return found
    raise AssertionError("unreachable")


def measure_once(
    client: AppClient,
    kind: str,
    indicator: dict[str, Any],
    indicators: Collection,
    measurements: Collection,
    turn: dict[str, Any],
    now: datetime,
) -> None:
    indicator_id, node = indicator["id"], indicators.node
    everything = [record for record in measurements.query() if is_measurement(record)]
    history = [r for r in everything if r["data"]["indicatorId"] == indicator_id]
    versions = list(indicators.history(indicator_id))

    def named(tool: str, at: datetime) -> bool:
        return named_tool(kind, versions, tool, at)

    last = next(scripted(measurements, history, named), None)
    if last and now - parse_time(last["createdAt"]) < MIN_INTERVAL:
        return
    good = [r for r in history if r["data"].get("status", "ok") == "ok"]
    last_good_record = next(scripted(measurements, good, named), None)
    last_good = parse_time(last_good_record["data"]["measuredAt"]) if last_good_record else None

    common = {
        "indicatorId": indicator_id,
        "unit": indicator["data"].get("unit"),
        "sourceKind": "script_tool",
        "scriptToolVersion": TOOL_VERSION,
    }
    try:
        aggregation = indicator["data"].get("aggregation")
        if aggregation == "count":
            raise Unmeasurable(
                'aggregation "count" counts measurements, not Tasks; use "sum" or "latest"'
            )
        spans = windows(indicator, last_good, now)
        if not spans:
            return  # Measured up to its deadline already.
        completed = completion_times(client, indicator, kind, node)
        written = []
        for window in spans:
            # "latest" needs the whole period so far; "sum" and "average" what is new.
            first = window.start if aggregation == "latest" else window.since
            value = sum(first <= at < window.until for at in completed)
            measured_at = format_time(window.measured_at)
            written.append({**common, "status": "ok", "value": value, "error": None, "measuredAt": measured_at})
    except (Unmeasurable, AidashError, KeyError, TypeError, ValueError) as err:
        # The Report shows the failure next to the last good value (d2).
        reason = str(err) if isinstance(err, (Unmeasurable, AidashError)) else f"unexpected data: {err!r}"
        written = [
            {**common, "status": "failed", "value": None, "error": reason[:500], "measuredAt": format_time(now)}
        ]
    measurements.batch(
        [
            {
                "op": "update",
                "id": turn["id"],
                "expected_version": turn["version"],
                "patch": {"turn": str(uuid.uuid4())},
            },
            *({"op": "insert", "data": entry} for entry in written),
        ]
    )
    try:
        protected = protected_periods(client, node, indicators, kind, now)
        if protected is not None:
            expire(measurements, everything, now, protected)
    except AidashError:
        pass  # The value is stored already; the next run tries the old ones again.


def main() -> int:
    try:
        measure(json.load(sys.stdin), client=get_client(), now=datetime.now(timezone.utc))
    except (Refused, Unmeasurable, AidashError, ValueError) as err:
        print(json.dumps({"status": "refused", "error": str(err)}), file=sys.stderr)
        return 1
    print("[]")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
