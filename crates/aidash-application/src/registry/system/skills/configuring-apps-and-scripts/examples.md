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
