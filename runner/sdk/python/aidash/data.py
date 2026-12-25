"""Aidash data namespace: Collection `records` plus the 8 read-only Aidash data kinds (#1866)."""

from __future__ import annotations

from pathlib import Path
from typing import Any, Sequence

from . import records
from .client import AidashError, AppClient, get_client

_DEFAULT_TASKS_SELECTION = (
    "items { id threadId node threadTitle cardNumber parentId title status "
    "kanbanColumn assignedAgent createdBy startedByDuty runsScript goalJudgment completedAt deadline createdAt updatedAt } "
    "total limit offset"
)
_DEFAULT_RUNS_SELECTION = (
    "items { id taskId threadId node agentId agentVersion status control "
    "startedAt endedAt costNanocredits unpricedCalls outputs { kind id } outputsHidden } "
    "total limit offset"
)
_DEFAULT_DRIVE_SELECTION = (
    "files { id driveId node path version size mediaType digest indexed contentUrl } "
    "total limit offset "
    "versions { id driveId node version author taskId createdAt }"
)
_DEFAULT_PEOPLE_SELECTION = (
    "members { subject displayName avatarUrl nodeRoles isTenantAdministrator } "
    "agents { node id version name description }"
)
_DEFAULT_DUTIES_SELECTION = (
    "items { id node threadId name enabled halt requester "
    "triggers { id kind fromNode node topic collectionName whileBusy schedule timeZone everySeconds } "
    "firings { id triggerId source occurredAt outcome taskId runId } } "
    "total limit offset"
)
_DEFAULT_DECISIONS_SELECTION = (
    "items { id kind node cardThreadId cardNumber waitingSince waitingSeconds link } "
    "total limit offset"
)
_DEFAULT_SPEND_SELECTION = (
    "items { id scopeKind scopeRef period softLimitNanocredits hardLimitNanocredits "
    "spentNanocredits unpricedCalls standing windowStart nextReset } "
    "total limit offset"
)
_DEFAULT_SETTINGS_SELECTION = (
    "viewer { subject displayName timeZone locale } "
    "tenant { name label defaultTimeZone } "
    "nodes { name label isDefault defaultTimeZone } "
    "budgets { id scopeKind scopeRef period softLimitNanocredits hardLimitNanocredits }"
)


def _validate_non_negative_int(value: int, name: str) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        raise AidashError(f"{name} must be a non-negative integer", code="INVALID")
    return value


def _query_kind(
    field: str,
    *,
    node: str | None = None,
    version: int | None = None,
    filter: dict[str, Any] | None = None,
    sort: Sequence[dict[str, Any]] | None = None,
    limit: int | None = None,
    offset: int | None = None,
    selection: str,
    coverage: str | None = None,
    require_node: bool = False,
    client: AppClient | None = None,
) -> Any:
    c = client or get_client()
    # All of the Tenant is no Node, not even the one the command runs in.
    resolved_node = node if coverage else c.resolve_node(node, required=require_node)
    arg_defs: list[str] = []
    call_args: list[str] = []
    variables: dict[str, Any] = {}
    if resolved_node is not None:
        arg_defs.append("$node: String")
        call_args.append("node: $node")
        variables["node"] = resolved_node
    if version is not None:
        arg_defs.append("$version: Int")
        call_args.append("version: $version")
        variables["version"] = _validate_non_negative_int(version, "version")
    if filter is not None:
        arg_defs.append("$filter: JSON")
        call_args.append("filter: $filter")
        variables["filter"] = filter
    if sort is not None:
        arg_defs.append("$sort: [SortSpecInput!]")
        call_args.append("sort: $sort")
        variables["sort"] = list(sort)
    if limit is not None:
        arg_defs.append("$limit: Int")
        call_args.append("limit: $limit")
        variables["limit"] = limit
    if offset is not None:
        arg_defs.append("$offset: Int")
        call_args.append("offset: $offset")
        variables["offset"] = offset
    if coverage is not None:
        arg_defs.append("$coverage: TaskCoverage!")
        call_args.append("coverage: $coverage")
        variables["coverage"] = coverage
    op_name = field[:1].upper() + field[1:]
    header = f"query {op_name}({', '.join(arg_defs)})" if arg_defs else f"query {op_name}"
    args_str = f"({', '.join(call_args)})" if call_args else ""
    sel = f" {{ {selection} }}" if selection else ""
    query = f"{header} {{ {field}{args_str}{sel} }}"
    return c.graphql(query, variables or None)[field]


def tasks(
    *,
    node: str | None = None,
    filter: dict[str, Any] | None = None,
    sort: Sequence[dict[str, Any]] | None = None,
    limit: int | None = None,
    offset: int | None = None,
    selection: str = _DEFAULT_TASKS_SELECTION,
    coverage: str | None = None,
    client: AppClient | None = None,
) -> Any:
    """Read Tasks and Cards (`aidash:tasks` Declared Effect, #1866).

    `coverage="COMPLETE"` gives every Task of the Tenant or is refused. It takes
    no `node`, `filter` or `sort`.
    """
    return _query_kind(
        "tasks",
        node=node,
        filter=filter,
        sort=sort,
        limit=limit,
        offset=offset,
        selection=selection,
        coverage=coverage,
        client=client,
    )


def runs(
    *,
    node: str | None = None,
    filter: dict[str, Any] | None = None,
    sort: Sequence[dict[str, Any]] | None = None,
    limit: int | None = None,
    offset: int | None = None,
    selection: str = _DEFAULT_RUNS_SELECTION,
    client: AppClient | None = None,
) -> Any:
    """Read Run statuses, timings, costs, and output refs (`aidash:runs`, #1866)."""
    return _query_kind(
        "runs",
        node=node,
        filter=filter,
        sort=sort,
        limit=limit,
        offset=offset,
        selection=selection,
        client=client,
    )


def drive(
    *,
    node: str | None = None,
    version: int | None = None,
    filter: dict[str, Any] | None = None,
    sort: Sequence[dict[str, Any]] | None = None,
    limit: int | None = None,
    offset: int | None = None,
    selection: str = _DEFAULT_DRIVE_SELECTION,
    client: AppClient | None = None,
) -> Any:
    """Read Drive files and Drive Version metadata (`aidash:drive`, #1866)."""
    return _query_kind(
        "drive",
        node=node,
        version=version,
        filter=filter,
        sort=sort,
        limit=limit,
        offset=offset,
        selection=selection,
        client=client,
    )


def drive_content(
    path: str,
    *,
    node: str | None = None,
    version: int | None = None,
    dest: str | Path | None = None,
    client: AppClient | None = None,
) -> bytes | dict[str, Any]:
    """Stream Drive file content from `GET /api/app/drive/content` (`aidash:drive`).

    Pass `dest` to stream directly to disk (handles files larger than 16 MiB).
    """
    if not path:
        raise AidashError("path is required", code="INVALID")
    c = client or get_client()
    resolved_node = c.resolve_node(node, required=True)
    params: dict[str, Any] = {"node": resolved_node, "path": path}
    if version is not None:
        params["version"] = _validate_non_negative_int(version, "version")
    return c.get_content("/api/app/drive/content", params=params, dest=dest)


def people(
    *,
    node: str | None = None,
    selection: str = _DEFAULT_PEOPLE_SELECTION,
    client: AppClient | None = None,
) -> Any:
    """Read member display info and approved Agents (`aidash:people`, #1866)."""
    return _query_kind(
        "people",
        node=node,
        selection=selection,
        client=client,
    )


def duties(
    *,
    node: str | None = None,
    filter: dict[str, Any] | None = None,
    sort: Sequence[dict[str, Any]] | None = None,
    limit: int | None = None,
    offset: int | None = None,
    selection: str = _DEFAULT_DUTIES_SELECTION,
    client: AppClient | None = None,
) -> Any:
    """Read Duty definitions and firings without event payloads (`aidash:duties`, #1866)."""
    return _query_kind(
        "duties",
        node=node,
        filter=filter,
        sort=sort,
        limit=limit,
        offset=offset,
        selection=selection,
        client=client,
    )


def decisions(
    *,
    node: str | None = None,
    filter: dict[str, Any] | None = None,
    sort: Sequence[dict[str, Any]] | None = None,
    limit: int | None = None,
    offset: int | None = None,
    selection: str = _DEFAULT_DECISIONS_SELECTION,
    client: AppClient | None = None,
) -> Any:
    """Read the acting person's pending decisions (`aidash:decisions`, #1866)."""
    return _query_kind(
        "decisions",
        node=node,
        filter=filter,
        sort=sort,
        limit=limit,
        offset=offset,
        selection=selection,
        client=client,
    )


def spend(
    *,
    node: str | None = None,
    filter: dict[str, Any] | None = None,
    sort: Sequence[dict[str, Any]] | None = None,
    limit: int | None = None,
    offset: int | None = None,
    selection: str = _DEFAULT_SPEND_SELECTION,
    client: AppClient | None = None,
) -> Any:
    """Read spend and Budget use within the reader's view (`aidash:spend`, #1866)."""
    return _query_kind(
        "spend",
        node=node,
        filter=filter,
        sort=sort,
        limit=limit,
        offset=offset,
        selection=selection,
        client=client,
    )


def settings(
    *,
    node: str | None = None,
    selection: str = _DEFAULT_SETTINGS_SELECTION,
    client: AppClient | None = None,
) -> Any:
    """Read allowlisted viewer, Tenant, and Node settings (`aidash:settings`, #1866)."""
    return _query_kind(
        "settings",
        node=node,
        selection=selection,
        client=client,
    )


__all__ = [
    "records",
    "tasks",
    "runs",
    "drive",
    "drive_content",
    "people",
    "duties",
    "decisions",
    "spend",
    "settings",
]
