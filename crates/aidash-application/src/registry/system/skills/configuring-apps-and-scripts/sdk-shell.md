# Script SDK for Shell (`aidash` CLI)

The `aidash` executable is preinstalled on `PATH` inside Execution Pods. It exposes the same operations as the Python and TypeScript SDKs, prints JSON to **stdout**, writes structured logs and errors (`{"error": "..."}`) to **stderr**, and exits `1` on failure.

Shell is supported for **Tenant-authored** Script tools and inline Routers/Watchers. **App-bundled** Script tools must use Python or TypeScript (Deno), not shell.

## Help and JSON input conventions

- `aidash help` — Command overview and topic list.
- `aidash help <topic>` — Detailed reference for `data`, `records`, `events`, `tools`, `model`, `agent`, `notify`, `me`, `log`, `effects`, or `examples`.
- Any JSON flag (`--filter`, `--sort`, `--data`, `--patch`, `--payload`, `--input`, `--schema`, `--output-schema`, `--draft`, `--operations`, `--aggregates`, `--group-by`, `--evidence`, `--include-references`) accepts a JSON literal, `-` (read from stdin), or `@path` (read from a file). `aidash model generate --input` falls back to raw text if the argument is not valid JSON. `aidash agent --prompt` accepts raw text, `-`, or `@path`.

## Core commands

```sh
aidash me
aidash notify --title "Sync complete" --body "3 records updated." --link "/nodes/main/apps/invoices"
aidash log info "processed row" --data '{"row": 1}'
```

- `aidash log <debug|info|warn|error> MESSAGE [--data JSON]` — Logs to stderr without polluting stdout.
- `aidash log write <debug|info|warn|error> MESSAGE [--data JSON]` — Records a line in the log of the running Script tool call via GraphQL `writeLog`.

## Collection Records (`aidash data records`)

Pass either `--collection NAME` or `--collection-id ID`, never both.

- `aidash data records query [--collection NAME | --collection-id ID] [--node NODE] [--filter JSON] [--sort JSON] [--limit N] [--offset N] [--include-deleted] [--include-references JSON]`
- `aidash data records get [--collection NAME | --collection-id ID] --id UUID [--node NODE] [--include-deleted]`
- `aidash data records versions [--collection NAME | --collection-id ID] --id UUID [--node NODE] [--limit N] [--offset N]`
- `aidash data records aggregate [--collection NAME | --collection-id ID] --aggregates JSON [--node NODE] [--filter JSON] [--group-by JSON]`
- `aidash data records insert [--collection NAME | --collection-id ID] --data JSON [--node NODE] [--evidence JSON] [--idempotency-key KEY]`
- `aidash data records update [--collection NAME | --collection-id ID] --id UUID --expected-version N --patch JSON [--node NODE] [--evidence JSON] [--idempotency-key KEY]`
- `aidash data records delete [--collection NAME | --collection-id ID] --id UUID --expected-version N [--node NODE] [--evidence JSON] [--idempotency-key KEY]`
- `aidash data records restore [--collection NAME | --collection-id ID] --id UUID [--node NODE] [--evidence JSON] [--idempotency-key KEY]`
- `aidash data records batch [--collection NAME | --collection-id ID] --operations JSON [--node NODE] [--idempotency-key KEY]`

Pass `--idempotency-key` to a Record write that may be repeated. Under the same key the write happens once, and a repeat returns the first result. A key belongs to its caller, operation and Collection. Another write under the same key is refused, and so is a repeat whose result retention has pruned.

## Read-only Aidash data (`aidash data <kind>`)

- `aidash data <tasks|runs|duties|decisions|spend> [--node NODE] [--filter JSON] [--sort JSON] [--limit N] [--offset N] [--selection GQL]`
- `aidash data drive [--node NODE] [--version N] [--filter JSON] [--sort JSON] [--limit N] [--offset N] [--selection GQL]`
- `aidash data <people|settings> [--node NODE] [--selection GQL]`
- `aidash data drive-content --path PATH [--node NODE] [--version N] [--out PATH]` (also accepts `drive_content`; omit `--out` to stream bytes to stdout, or pass `--out PATH` for files larger than 16 MiB).

## Events, tools, models, and Agents

- `aidash events send --topic TOPIC --payload JSON [--node NODE] [--key KEY] [--idempotency-key KEY]`
- `aidash events send-later --topic TOPIC --payload JSON --key KEY (--delay-seconds N | --deliver-at RFC3339) [--node NODE] [--idempotency-key KEY]` (also accepts `send_later`)
- `aidash events cancel --topic TOPIC --key KEY [--node NODE]`
- `aidash tools get --id ID --version VERSION [--node NODE]`
- `aidash tools call --ref normalize-invoice@1.2.0 --input '{"raw":"inv 42"}' [--node NODE] [--idempotency-key KEY]`
  Prints the tool's output, or exits `1` when the call did not succeed.
- `aidash model generate --model NAME --input TEXT_OR_JSON [--node NODE] [--instructions TEXT] [--schema JSON] [--max-output-tokens N] [--retry-key KEY] [--idempotency-key KEY]`
- `aidash agent run (--agent REF | --policy-id NAME [--reason TEXT] [--draft JSON]) --title TEXT --prompt TEXT [--output-schema JSON] [--thread-id UUID] [--node NODE] [--idempotency-key KEY] [--timeout-secs N]`
- `aidash agent start --event-key KEY (--agent REF | --policy-id NAME [--reason TEXT] [--draft JSON]) --title TEXT --prompt TEXT [--output-schema JSON] [--thread-id UUID] [--node NODE] [--idempotency-key KEY]`

## Environment variables

Uses the same variables as Python: `AIDASH_API_URL`, `AIDASH_APP_TOKEN`, `AIDASH_NODE`, `AIDASH_SDK_MOCK_MODELS`, and `AIDASH_SDK_MOCK_STATE_FILE`.
