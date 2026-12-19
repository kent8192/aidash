"""Command-line interface backing `runner/sdk/bin/aidash`."""

from __future__ import annotations

import argparse
import json
from pathlib import Path
import sys
from typing import Any, Sequence

from . import agent, data, events, log, model, tools
from .client import AidashError
from .help_topics import get_help
from .me import me as fetch_me
from .notify import notify as send_notify


def _load_json_arg(raw: str, *, allow_text: bool = False) -> Any:
    if raw == "-":
        text = sys.stdin.read()
    elif raw.startswith("@"):
        text = Path(raw[1:]).read_text(encoding="utf-8")
    else:
        text = raw
    try:
        return json.loads(text)
    except ValueError as err:
        if allow_text:
            return text
        raise AidashError(f"invalid JSON argument: {err}", code="INVALID") from err


def _load_text_arg(raw: str) -> str:
    if raw == "-":
        return sys.stdin.read()
    if raw.startswith("@"):
        return Path(raw[1:]).read_text(encoding="utf-8")
    return raw


def _print_json(value: Any) -> None:
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="aidash", add_help=True)
    sub = parser.add_subparsers(dest="command", required=True)

    p_help = sub.add_parser("help", help="Show SDK documentation topics")
    p_help.add_argument("topic", nargs="?")

    sub.add_parser("me", help="Return acting Tenant and subject")

    p_notify = sub.add_parser("notify", help="Send a notice to the acting person")
    p_notify.add_argument("--title", required=True)
    p_notify.add_argument("--body", required=True)
    p_notify.add_argument("--link")

    p_data = sub.add_parser("data", help="Access Records and read-only Aidash data")
    data_sub = p_data.add_subparsers(dest="kind", required=True)

    p_records = data_sub.add_parser("records", help="Versioned Collection Records")
    rec_sub = p_records.add_subparsers(dest="op", required=True)

    def add_col_args(p: argparse.ArgumentParser) -> None:
        p.add_argument("--collection")
        p.add_argument("--collection-id")
        p.add_argument("--node")

    p_rq = rec_sub.add_parser("query")
    add_col_args(p_rq)
    p_rq.add_argument("--filter")
    p_rq.add_argument("--sort")
    p_rq.add_argument("--limit", type=int)
    p_rq.add_argument("--offset", type=int)
    p_rq.add_argument("--include-deleted", action="store_true")
    p_rq.add_argument("--include-references")

    p_rg = rec_sub.add_parser("get")
    add_col_args(p_rg)
    p_rg.add_argument("--id", required=True)
    p_rg.add_argument("--include-deleted", action="store_true")

    p_rv = rec_sub.add_parser("versions")
    add_col_args(p_rv)
    p_rv.add_argument("--id", required=True)
    p_rv.add_argument("--limit", type=int)
    p_rv.add_argument("--offset", type=int)

    p_ra = rec_sub.add_parser("aggregate")
    add_col_args(p_ra)
    p_ra.add_argument("--aggregates", required=True)
    p_ra.add_argument("--filter")
    p_ra.add_argument("--group-by")

    p_ri = rec_sub.add_parser("insert")
    add_col_args(p_ri)
    p_ri.add_argument("--data", required=True)
    p_ri.add_argument("--evidence")
    p_ri.add_argument("--idempotency-key")

    p_ru = rec_sub.add_parser("update")
    add_col_args(p_ru)
    p_ru.add_argument("--id", required=True)
    p_ru.add_argument("--expected-version", type=int, required=True)
    p_ru.add_argument("--patch", required=True)
    p_ru.add_argument("--evidence")
    p_ru.add_argument("--idempotency-key")

    p_rd = rec_sub.add_parser("delete")
    add_col_args(p_rd)
    p_rd.add_argument("--id", required=True)
    p_rd.add_argument("--expected-version", type=int, required=True)
    p_rd.add_argument("--evidence")
    p_rd.add_argument("--idempotency-key")

    p_rr = rec_sub.add_parser("restore")
    add_col_args(p_rr)
    p_rr.add_argument("--id", required=True)
    p_rr.add_argument("--evidence")
    p_rr.add_argument("--idempotency-key")

    p_rb = rec_sub.add_parser("batch")
    add_col_args(p_rb)
    p_rb.add_argument("--operations", required=True)
    p_rb.add_argument("--idempotency-key")

    for kind in ("tasks", "runs", "duties", "decisions", "spend"):
        pk = data_sub.add_parser(kind)
        pk.add_argument("--node")
        pk.add_argument("--filter")
        pk.add_argument("--sort")
        pk.add_argument("--limit", type=int)
        pk.add_argument("--offset", type=int)
        pk.add_argument("--selection")

    p_drive = data_sub.add_parser("drive")
    p_drive.add_argument("--node")
    p_drive.add_argument("--version", type=int)
    p_drive.add_argument("--filter")
    p_drive.add_argument("--sort")
    p_drive.add_argument("--limit", type=int)
    p_drive.add_argument("--offset", type=int)
    p_drive.add_argument("--selection")

    p_people = data_sub.add_parser("people")
    p_people.add_argument("--node")
    p_people.add_argument("--selection")

    p_settings = data_sub.add_parser("settings")
    p_settings.add_argument("--node")
    p_settings.add_argument("--selection")

    for dc_name in ("drive-content", "drive_content"):
        p_dc = data_sub.add_parser(dc_name)
        p_dc.add_argument("--path", required=True)
        p_dc.add_argument("--node")
        p_dc.add_argument("--version", type=int)
        p_dc.add_argument("--out")

    p_events = sub.add_parser("events", help="Send, schedule, or cancel events")
    ev_sub = p_events.add_subparsers(dest="op", required=True)

    p_es = ev_sub.add_parser("send")
    p_es.add_argument("--topic", required=True)
    p_es.add_argument("--payload", required=True)
    p_es.add_argument("--node")
    p_es.add_argument("--key")
    p_es.add_argument("--idempotency-key")

    for sl_name in ("send-later", "send_later"):
        p_esl = ev_sub.add_parser(sl_name)
        p_esl.add_argument("--topic", required=True)
        p_esl.add_argument("--payload", required=True)
        p_esl.add_argument("--delay-seconds", type=int)
        p_esl.add_argument("--deliver-at")
        p_esl.add_argument("--node")
        p_esl.add_argument("--key", required=True)
        p_esl.add_argument("--idempotency-key")

    p_ec = ev_sub.add_parser("cancel")
    p_ec.add_argument("--topic", required=True)
    p_ec.add_argument("--key", required=True)
    p_ec.add_argument("--node")
    p_ec.add_argument("--idempotency-key")

    p_tools = sub.add_parser("tools", help="Inspect or call registered Script tools")
    tools_sub = p_tools.add_subparsers(dest="op", required=True)
    p_tg = tools_sub.add_parser("get")
    p_tg.add_argument("--id", required=True)
    p_tg.add_argument("--version", required=True)
    p_tg.add_argument("--node")
    p_tc = tools_sub.add_parser("call")
    p_tc.add_argument("--ref", required=True)
    p_tc.add_argument("--input", required=True)
    p_tc.add_argument("--node")
    p_tc.add_argument("--call-chain")
    p_tc.add_argument("--idempotency-key")

    p_model = sub.add_parser("model", help="Call a catalog-approved model")
    model_sub = p_model.add_subparsers(dest="op", required=True)
    p_mg = model_sub.add_parser("generate")
    p_mg.add_argument("--model", required=True)
    p_mg.add_argument("--input", required=True)
    p_mg.add_argument("--node")
    p_mg.add_argument("--instructions")
    p_mg.add_argument("--schema")
    p_mg.add_argument("--max-output-tokens", type=int)
    p_mg.add_argument("--retry-key")
    p_mg.add_argument("--idempotency-key")

    p_agent = sub.add_parser("agent", help="Run or start an approved Agent")
    agent_sub = p_agent.add_subparsers(dest="op", required=True)
    for op_name in ("run", "start"):
        pa = agent_sub.add_parser(op_name)
        pa.add_argument("--agent")
        pa.add_argument("--policy-id")
        pa.add_argument("--reason")
        pa.add_argument("--draft")
        pa.add_argument("--title", required=True)
        pa.add_argument("--prompt", required=True)
        pa.add_argument("--output-schema")
        pa.add_argument("--thread-id")
        pa.add_argument("--node")
        pa.add_argument("--idempotency-key")
        if op_name == "start":
            pa.add_argument("--event-key", required=True)
        else:
            pa.add_argument("--event-key")
            pa.add_argument("--timeout-secs", type=int)

    p_log = sub.add_parser("log", help="Write structured JSON log to stderr or via writeLog")
    log_sub = p_log.add_subparsers(dest="level", required=True)
    for lvl in ("debug", "info", "warn", "error"):
        pl = log_sub.add_parser(lvl)
        pl.add_argument("message")
        pl.add_argument("--data")
    p_lw = log_sub.add_parser("write", help="Record a structured log via GraphQL writeLog")
    p_lw.add_argument("log_level", choices=("debug", "info", "warn", "error"))
    p_lw.add_argument("message")
    p_lw.add_argument("--invocation-id")
    p_lw.add_argument("--data")

    return parser


def main(argv: Sequence[str] | None = None) -> int:
    """Entry point for the `aidash` shell CLI."""
    parser = _build_parser()
    try:
        args = parser.parse_args(argv)
        if args.command == "help":
            sys.stdout.write(get_help(args.topic))
            return 0
        if args.command == "me":
            _print_json(fetch_me())
            return 0
        if args.command == "notify":
            _print_json(send_notify(args.title, args.body, link=args.link))
            return 0
        if args.command == "log":
            fields = _load_json_arg(args.data) if args.data is not None else None
            if fields is not None and not isinstance(fields, dict):
                raise AidashError("--data must be a JSON object", code="INVALID")
            if args.level == "write":
                _print_json(
                    log.write(
                        args.log_level,
                        args.message,
                        invocation_id=args.invocation_id,
                        fields=fields,
                    )
                )
            else:
                getattr(log, args.level)(args.message, **(fields or {}))
            return 0
        if args.command == "data":
            if args.kind == "records":
                op = args.op
                if op == "query":
                    result = data.records.query(
                        args.collection,
                        node=args.node,
                        collection_id=args.collection_id,
                        filter=_load_json_arg(args.filter) if args.filter else None,
                        sort=_load_json_arg(args.sort) if args.sort else None,
                        limit=args.limit,
                        offset=args.offset,
                        include_deleted=args.include_deleted,
                        include_references=_load_json_arg(args.include_references)
                        if args.include_references
                        else None,
                    )
                elif op == "get":
                    result = data.records.get(
                        args.collection,
                        args.id,
                        node=args.node,
                        collection_id=args.collection_id,
                        include_deleted=args.include_deleted,
                    )
                elif op == "versions":
                    result = data.records.versions(
                        args.collection,
                        args.id,
                        node=args.node,
                        collection_id=args.collection_id,
                        limit=args.limit,
                        offset=args.offset,
                    )
                elif op == "aggregate":
                    result = data.records.aggregate(
                        args.collection,
                        _load_json_arg(args.aggregates),
                        node=args.node,
                        collection_id=args.collection_id,
                        filter=_load_json_arg(args.filter) if args.filter else None,
                        group_by=_load_json_arg(args.group_by) if args.group_by else None,
                    )
                elif op == "insert":
                    result = data.records.insert(
                        args.collection,
                        _load_json_arg(args.data),
                        node=args.node,
                        collection_id=args.collection_id,
                        evidence=_load_json_arg(args.evidence) if args.evidence else None,
                        idempotency_key=args.idempotency_key,
                    )
                elif op == "update":
                    result = data.records.update(
                        args.collection,
                        args.id,
                        args.expected_version,
                        _load_json_arg(args.patch),
                        node=args.node,
                        collection_id=args.collection_id,
                        evidence=_load_json_arg(args.evidence) if args.evidence else None,
                        idempotency_key=args.idempotency_key,
                    )
                elif op == "delete":
                    result = data.records.delete(
                        args.collection,
                        args.id,
                        args.expected_version,
                        node=args.node,
                        collection_id=args.collection_id,
                        evidence=_load_json_arg(args.evidence) if args.evidence else None,
                        idempotency_key=args.idempotency_key,
                    )
                elif op == "restore":
                    result = data.records.restore(
                        args.collection,
                        args.id,
                        node=args.node,
                        collection_id=args.collection_id,
                        evidence=_load_json_arg(args.evidence) if args.evidence else None,
                        idempotency_key=args.idempotency_key,
                    )
                else:
                    result = data.records.batch(
                        args.collection,
                        _load_json_arg(args.operations),
                        node=args.node,
                        collection_id=args.collection_id,
                        idempotency_key=args.idempotency_key,
                    )
                _print_json(result)
                return 0
            if args.kind in ("drive-content", "drive_content"):
                content = data.drive_content(
                    args.path,
                    node=args.node,
                    version=args.version,
                    dest=args.out,
                )
                if args.out:
                    _print_json(content)
                else:
                    assert isinstance(content, bytes)
                    sys.stdout.buffer.write(content)
                    sys.stdout.buffer.flush()
                return 0
            if args.kind in ("people", "settings"):
                kwargs: dict[str, Any] = {"node": args.node}
                if args.selection is not None:
                    kwargs["selection"] = args.selection
                _print_json(getattr(data, args.kind)(**kwargs))
                return 0
            kwargs = {
                "node": args.node,
                "filter": _load_json_arg(args.filter) if args.filter else None,
                "sort": _load_json_arg(args.sort) if args.sort else None,
                "limit": args.limit,
                "offset": args.offset,
            }
            if args.kind == "drive" and args.version is not None:
                kwargs["version"] = args.version
            if args.selection is not None:
                kwargs["selection"] = args.selection
            _print_json(getattr(data, args.kind)(**kwargs))
            return 0
        if args.command == "events":
            if args.op == "send":
                _print_json(
                    events.send(
                        args.topic,
                        _load_json_arg(args.payload),
                        node=args.node,
                        key=args.key,
                        idempotency_key=args.idempotency_key,
                    )
                )
            elif args.op in ("send-later", "send_later"):
                _print_json(
                    events.send_later(
                        args.topic,
                        _load_json_arg(args.payload),
                        delay_seconds=args.delay_seconds,
                        deliver_at=args.deliver_at,
                        node=args.node,
                        key=args.key,
                        idempotency_key=args.idempotency_key,
                    )
                )
            else:
                _print_json(
                    events.cancel(
                        args.topic,
                        args.key,
                        node=args.node,
                        idempotency_key=args.idempotency_key,
                    )
                )
            return 0
        if args.command == "tools":
            if args.op == "get":
                _print_json(tools.get(args.id, args.version, node=args.node))
            else:
                call_chain = _load_json_arg(args.call_chain) if args.call_chain else None
                if call_chain is not None and (
                    not isinstance(call_chain, list)
                    or not all(isinstance(item, str) for item in call_chain)
                ):
                    raise AidashError("--call-chain must be a JSON array of strings", code="INVALID")
                _print_json(
                    tools.call(
                        args.ref,
                        _load_json_arg(args.input),
                        idempotency_key=args.idempotency_key,
                        node=args.node,
                        call_chain=call_chain,
                    )
                )
            return 0
        if args.command == "model":
            _print_json(
                model.generate(
                    args.model,
                    _load_json_arg(args.input, allow_text=True),
                    schema=_load_json_arg(args.schema) if args.schema else None,
                    idempotency_key=args.idempotency_key,
                    node=args.node,
                    instructions=args.instructions,
                    max_output_tokens=args.max_output_tokens,
                    retry_key=args.retry_key,
                )
            )
            return 0
        if args.command == "agent":
            draft = _load_json_arg(args.draft) if args.draft else None
            output_schema = _load_json_arg(args.output_schema) if args.output_schema else None
            prompt = _load_text_arg(args.prompt)
            if args.op == "run":
                _print_json(
                    agent.run(
                        args.agent,
                        policy_id=args.policy_id,
                        reason=args.reason,
                        draft=draft,
                        title=args.title,
                        prompt=prompt,
                        output_schema=output_schema,
                        event_key=args.event_key,
                        thread_id=args.thread_id,
                        node=args.node,
                        idempotency_key=args.idempotency_key,
                        timeout_secs=args.timeout_secs,
                    )
                )
            else:
                _print_json(
                    agent.start(
                        args.agent,
                        event_key=args.event_key,
                        policy_id=args.policy_id,
                        reason=args.reason,
                        draft=draft,
                        title=args.title,
                        prompt=prompt,
                        output_schema=output_schema,
                        thread_id=args.thread_id,
                        node=args.node,
                        idempotency_key=args.idempotency_key,
                    )
                )
            return 0
    except (AidashError, KeyError, OSError) as err:
        sys.stderr.write(json.dumps({"error": str(err)}) + "\n")
        sys.stderr.flush()
        return 1
    return 0
