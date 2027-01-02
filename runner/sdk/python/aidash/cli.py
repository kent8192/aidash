"""Shell entry point. Read JSON input from stdin and emit a single result."""

import argparse
from dataclasses import asdict
import json
import sys

from .client import AidashError, PRODUCT_DATA, WorkspaceClient, script_context


def main() -> int:
    parser = argparse.ArgumentParser(prog="aidash", description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("context", "collections", "scripts", *PRODUCT_DATA):
        commands.add_parser(name)
    commands.add_parser("task").add_argument("task_id")
    commands.add_parser("records").add_argument("slug")
    create = commands.add_parser("create-record")
    create.add_argument("slug")
    update = commands.add_parser("update-record")
    update.add_argument("slug")
    update.add_argument("record_id")
    update.add_argument("--expected-version", type=int, required=True)
    invoke = commands.add_parser("invoke-script")
    invoke.add_argument("script_id")
    invoke.add_argument("--version", required=True)
    for command in (create, update, invoke):
        command.add_argument("--idempotency-key", required=True)
    args = parser.parse_args()
    try:
        if args.command == "context":
            result = asdict(script_context())
        else:
            client = WorkspaceClient()
            match args.command:
                case "collections":
                    result = client.collections()
                case "scripts":
                    result = client.scripts()
                case "task":
                    result = client.task(args.task_id)
                case "records":
                    result = client.records(args.slug)
                case "create-record":
                    result = client.create_record(
                        args.slug, json.load(sys.stdin), idempotency_key=args.idempotency_key,
                    )
                case "update-record":
                    result = client.update_record(
                        args.slug, args.record_id, json.load(sys.stdin),
                        expected_version=args.expected_version, idempotency_key=args.idempotency_key,
                    )
                case "invoke-script":
                    result = client.invoke_script(
                        args.script_id, json.load(sys.stdin),
                        version=args.version, idempotency_key=args.idempotency_key,
                    )
                case _:
                    result = client.read_product(args.command)
        print(json.dumps(result, allow_nan=False))
    except (AidashError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0
