# Script Tool Examples

All examples follow the JSON-on-stdin, JSON-on-stdout contract and keep logs on stderr.

## 1. Pure invoice ID normalization (Python)

Declared Effects: `[]` (`pure`). `replay`: `"read_only"`.

```python
import json
import re
import sys


def normalize_invoice(raw: str) -> str:
    return re.sub(r"[^A-Z0-9]+", "-", raw.strip().upper()).strip("-")


def main() -> None:
    payload = json.load(sys.stdin)
    raw = payload["raw"]
    if not isinstance(raw, str) or not raw.strip():
        raise ValueError("raw must be a non-empty string")
    print(json.dumps({"invoice_id": normalize_invoice(raw)}))


if __name__ == "__main__":
    main()
```

Example test: input `{"raw": " inv / 2026_0042 "}` -> expected output `{"invoice_id": "INV-2026-0042"}`.

## 2. Pure lab measurement summary (TypeScript / Deno)

Declared Effects: `[]` (`pure`, runs with zero `--allow-*` permissions). `replay`: `"read_only"`.

```ts
interface MeasurementInput {
  values: number[];
}

const input = JSON.parse(
  await new Response(Deno.stdin.readable).text(),
) as MeasurementInput;

if (!Array.isArray(input.values) || input.values.length === 0) {
  throw new Error("values must be a non-empty array of numbers");
}

const count = input.values.length;
const min = Math.min(...input.values);
const max = Math.max(...input.values);
const sum = input.values.reduce((acc, value) => acc + value, 0);
const mean = sum / count;

console.log(JSON.stringify({ count, min, max, sum, mean }));
```

Example test: input `{"values": [2.0, 4.0, 6.0]}` -> expected output `{"count": 3, "min": 2, "max": 6, "sum": 12, "mean": 4}`.

## 3. Classification with mocked `model.generate` (Python)

Declared Effects: `["model:classifier-model"]`. `replay`: `"read_only"`.

```python
import json
import sys

import aidash

CATEGORY_SCHEMA = {
    "type": "object",
    "required": ["category", "urgent"],
    "additionalProperties": False,
    "properties": {
        "category": {"type": "string", "enum": ["billing", "technical", "general"]},
        "urgent": {"type": "boolean"},
    },
}


def main() -> None:
    payload = json.load(sys.stdin)
    model_name = payload["model"]
    text = payload["text"]
    aidash.log.info("classifying message", model=model_name)
    result = aidash.model.generate(
        model_name,
        text,
        schema=CATEGORY_SCHEMA,
        idempotency_key=payload.get("idempotency_key"),
    )
    print(json.dumps(result))


if __name__ == "__main__":
    main()
```

Example test (zero network access, zero cost):

- Env: `AIDASH_SDK_MOCK_MODELS='{"classifier-model":[{"output":{"category":"billing","urgent":true}}]}'`
- Input: `{"model": "classifier-model", "text": "Duplicate charge on invoice 42"}`
- Expected output: `{"category": "billing", "urgent": true}`

## 4. Same mocked `model.generate` pattern (TypeScript / Deno)

Declared Effects: `["model:classifier-model"]`. `replay`: `"read_only"`.

```ts
import { log, model } from "aidash";

const CATEGORY_SCHEMA = {
  type: "object",
  required: ["category", "urgent"],
  additionalProperties: false,
  properties: {
    category: { type: "string", enum: ["billing", "technical", "general"] },
    urgent: { type: "boolean" },
  },
};

const payload = JSON.parse(await new Response(Deno.stdin.readable).text()) as {
  model: string;
  text: string;
  idempotency_key?: string;
};

log.info("classifying message", { model: payload.model });
const result = await model.generate(
  payload.model,
  payload.text,
  CATEGORY_SCHEMA,
  payload.idempotency_key,
);
console.log(JSON.stringify(result));
```

Example test (zero network access, zero cost):

- Env: `AIDASH_SDK_MOCK_MODELS='{"classifier-model":[{"output":{"category":"billing","urgent":true}}]}'`
- Input: `{"model": "classifier-model", "text": "Duplicate charge on invoice 42"}`
- Expected output: `{"category": "billing", "urgent": true}`

## 5. App API GraphQL operations (Python)

Verified verbatim against the static App API GraphQL schema by `runner/test_script_sdk.py` (`#1657 d28`).

```python
import json
import sys

import aidash


def main() -> None:
    payload = json.load(sys.stdin)
    node = payload["node"]
    tool_info = aidash.tools.get("normalize-invoice", "1.2.0", node=node)
    tool_output = aidash.tools.call(
        "normalize-invoice@1.2.0",
        {"raw": payload["raw"]},
        idempotency_key="idem-tool-1",
        node=node,
        call_chain=[],
    )
    classification = aidash.model.generate(
        payload["model"],
        payload["raw"],
        schema={"type": "object", "required": ["category"]},
        node=node,
        instructions="Classify the invoice.",
        max_output_tokens=128,
        retry_key="retry-model-1",
    )
    run_result = aidash.agent.run(
        "reviewer@1.0.0",
        title="Review invoice",
        prompt="Review the normalized invoice.",
        output_schema={"type": "object", "required": ["approved"]},
        node=node,
        timeout_secs=60,
    )
    start_result = aidash.agent.start(
        policy_id="auto-draft",
        reason="Draft follow-up summary",
        draft={"instructions": "Summarize", "model": payload["model"], "tools": []},
        event_key="review-job-1",
        title="Draft summary",
        prompt="Summarize the review result.",
        node=node,
    )
    emitted = aidash.events.send("invoice.ready", {"tool": tool_output}, node=node, key="ev-now-1")
    scheduled = aidash.events.send_later(
        "invoice.followup",
        {"tool": tool_output},
        deliver_at="2026-12-20T00:00:00Z",
        node=node,
        key="ev-later-1",
    )
    cancelled = aidash.events.cancel("invoice.followup", "ev-later-1", node=node)
    logged = aidash.log.write(
        "info",
        "completed workflow",
        invocation_id="01950000-0000-7000-8000-000000000001",
        fields={"ok": True},
    )
    print(
        json.dumps(
            {
                "toolInfoId": tool_info["id"],
                "toolOutput": tool_output,
                "classification": classification,
                "runStatus": run_result["status"],
                "startEventKey": start_result["eventKey"],
                "eventId": emitted["eventId"],
                "delayed": scheduled["delayed"],
                "cancelled": cancelled["cancelled"],
                "logRecorded": logged["recorded"],
            }
        )
    )


if __name__ == "__main__":
    main()
```

## 6. App API GraphQL operations (TypeScript / Deno)

Verified verbatim against the static App API GraphQL schema by `runner/test_script_sdk.py` (`#1657 d28`).

```ts
import { agent, events, log, model, tools } from "aidash";

const payload = JSON.parse(await new Response(Deno.stdin.readable).text()) as {
  node: string;
  raw: string;
  model: string;
};

const toolInfo = await tools.get("normalize-invoice", "1.2.0", {
  node: payload.node,
});
const toolOutput = await tools.call(
  "normalize-invoice@1.2.0",
  { raw: payload.raw },
  "idem-tool-1",
  { node: payload.node, callChain: [] },
);
const classification = await model.generate(
  payload.model,
  payload.raw,
  { type: "object", required: ["category"] },
  undefined,
  {
    node: payload.node,
    instructions: "Classify the invoice.",
    maxOutputTokens: 128,
    retryKey: "retry-model-1",
  },
);
const runResult = await agent.run({
  agent: "reviewer@1.0.0",
  title: "Review invoice",
  prompt: "Review the normalized invoice.",
  outputSchema: { type: "object", required: ["approved"] },
  node: payload.node,
  timeoutSecs: 60,
});
const startResult = await agent.start({
  policyId: "auto-draft",
  reason: "Draft follow-up summary",
  draft: { instructions: "Summarize", model: payload.model, tools: [] },
  eventKey: "review-job-1",
  title: "Draft summary",
  prompt: "Summarize the review result.",
  node: payload.node,
});
const emitted = await events.send(
  "invoice.ready",
  { tool: toolOutput },
  { node: payload.node, key: "ev-now-1" },
);
const scheduled = await events.sendLater(
  "invoice.followup",
  { tool: toolOutput },
  {
    node: payload.node,
    key: "ev-later-1",
    deliverAt: "2026-12-20T00:00:00Z",
  },
);
const cancelled = await events.cancel("invoice.followup", "ev-later-1", {
  node: payload.node,
});
const logged = await log.write("info", "completed workflow", {
  invocationId: "01950000-0000-7000-8000-000000000001",
  fields: { ok: true },
});

console.log(
  JSON.stringify({
    toolInfoId: toolInfo.id,
    toolOutput,
    classification,
    runStatus: runResult.status,
    startEventKey: startResult.eventKey,
    eventId: emitted.eventId,
    delayed: scheduled.delayed,
    cancelled: cancelled.cancelled,
    logRecorded: logged.recorded,
  }),
);
```
