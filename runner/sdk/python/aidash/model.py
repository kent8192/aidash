"""Single-shot model calls with JSON Schema validation and deterministic mock support (#1657)."""

from __future__ import annotations

import json
import math
import os
from pathlib import Path
import re
from typing import Any

from .client import WAIT_TIMEOUT_SECONDS, AidashError, AppClient, SchemaValidationError, get_client

try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX fallback
    fcntl = None  # type: ignore[assignment]

_ENVELOPE_KEYS = frozenset({"model", "output", "response", "text", "error"})
_MOCK_STATE: dict[str, Any] = {"raw": None, "index": 0, "by_model": {}}

_MUTATION_GENERATE_WITH_MODEL = """
mutation GenerateWithModel($input: GenerateWithModelInput!) {
  generateWithModel(input: $input) {
    modelCallId
    model
    text
    structuredOutput
    inputTokens
    outputTokens
  }
}
"""


def _is_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def _is_number(value: Any) -> bool:
    if isinstance(value, bool):
        return False
    if isinstance(value, int):
        return True
    return isinstance(value, float) and math.isfinite(value)


def _json_equal(left: Any, right: Any) -> bool:
    if type(left) is bool or type(right) is bool:
        return type(left) is type(right) and left == right
    if _is_number(left) and _is_number(right):
        return left == right
    if type(left) is not type(right):
        return False
    if isinstance(left, list):
        return len(left) == len(right) and all(_json_equal(a, b) for a, b in zip(left, right))
    if isinstance(left, dict):
        return left.keys() == right.keys() and all(_json_equal(left[k], right[k]) for k in left)
    return left == right


def _matches_type(value: Any, expected: str) -> bool:
    if expected == "object":
        return isinstance(value, dict)
    if expected == "array":
        return isinstance(value, list)
    if expected == "string":
        return isinstance(value, str)
    if expected == "integer":
        # JSON Schema has one number type: 1.0 is an integer, as the server says.
        return _is_number(value) and value == int(value)
    if expected == "number":
        return _is_number(value)
    if expected == "boolean":
        return isinstance(value, bool)
    if expected == "null":
        return value is None
    raise SchemaValidationError(f"unsupported schema type '{expected}'")


def _resolve_ref(ref: str, root: dict[str, Any], path: str) -> dict[str, Any] | bool:
    if ref == "#":
        return root
    if not ref.startswith("#/"):
        raise SchemaValidationError(f"unsupported external $ref '{ref}'", path=path)
    current: Any = root
    for token in ref[2:].split("/"):
        unescaped = token.replace("~1", "/").replace("~0", "~")
        if isinstance(current, dict) and unescaped in current:
            current = current[unescaped]
        elif isinstance(current, list):
            try:
                current = current[int(unescaped)]
            except (ValueError, IndexError) as err:
                raise SchemaValidationError(f"unresolvable $ref '{ref}'", path=path) from err
        else:
            raise SchemaValidationError(f"unresolvable $ref '{ref}'", path=path)
    if not isinstance(current, (dict, bool)):
        raise SchemaValidationError(f"$ref '{ref}' did not resolve to a schema", path=path)
    return current


def validate_json_schema(value: Any, schema: dict[str, Any] | bool, *, path: str = "$", root: dict[str, Any] | None = None) -> None:
    """Validate `value` against a JSON Schema subset using only the stdlib."""
    if isinstance(schema, bool):
        if not schema:
            raise SchemaValidationError("value rejected by false schema", path=path)
        return
    if not isinstance(schema, dict):
        raise SchemaValidationError("schema must be an object or boolean", path=path)
    root_schema = schema if root is None else root

    if "$ref" in schema:
        target = _resolve_ref(str(schema["$ref"]), root_schema, path)
        validate_json_schema(value, target, path=path, root=root_schema)

    if "const" in schema and not _json_equal(value, schema["const"]):
        raise SchemaValidationError(
            f"expected constant {schema['const']!r}, got {value!r}",
            path=path,
        )

    if "enum" in schema:
        choices = schema["enum"]
        if not any(_json_equal(value, choice) for choice in choices):
            raise SchemaValidationError(
                f"value {value!r} is not in enum {choices!r}",
                path=path,
            )

    if "type" in schema:
        expected_type = schema["type"]
        if isinstance(expected_type, list):
            if not any(_matches_type(value, t) for t in expected_type):
                raise SchemaValidationError(
                    f"expected one of types {expected_type!r}, got {type(value).__name__}",
                    path=path,
                )
        elif not _matches_type(value, expected_type):
            raise SchemaValidationError(
                f"expected type '{expected_type}', got {type(value).__name__}",
                path=path,
            )

    if isinstance(value, str):
        if "minLength" in schema and len(value) < schema["minLength"]:
            raise SchemaValidationError(
                f"string length {len(value)} is less than minLength {schema['minLength']}",
                path=path,
            )
        if "maxLength" in schema and len(value) > schema["maxLength"]:
            raise SchemaValidationError(
                f"string length {len(value)} exceeds maxLength {schema['maxLength']}",
                path=path,
            )
        if "pattern" in schema and re.search(schema["pattern"], value) is None:
            raise SchemaValidationError(
                f"string {value!r} does not match pattern {schema['pattern']!r}",
                path=path,
            )

    if _is_number(value):
        if "minimum" in schema and value < schema["minimum"]:
            raise SchemaValidationError(f"{value} < minimum {schema['minimum']}", path=path)
        if "maximum" in schema and value > schema["maximum"]:
            raise SchemaValidationError(f"{value} > maximum {schema['maximum']}", path=path)
        if "exclusiveMinimum" in schema:
            ex_min = schema["exclusiveMinimum"]
            if isinstance(ex_min, bool):
                if ex_min and "minimum" in schema and value <= schema["minimum"]:
                    raise SchemaValidationError(f"{value} <= minimum {schema['minimum']}", path=path)
            elif value <= ex_min:
                raise SchemaValidationError(f"{value} <= exclusiveMinimum {ex_min}", path=path)
        if "exclusiveMaximum" in schema:
            ex_max = schema["exclusiveMaximum"]
            if isinstance(ex_max, bool):
                if ex_max and "maximum" in schema and value >= schema["maximum"]:
                    raise SchemaValidationError(f"{value} >= maximum {schema['maximum']}", path=path)
            elif value >= ex_max:
                raise SchemaValidationError(f"{value} >= exclusiveMaximum {ex_max}", path=path)
        if "multipleOf" in schema:
            divisor = schema["multipleOf"]
            if not _is_number(divisor) or divisor <= 0:
                raise SchemaValidationError("multipleOf must be a positive number", path=path)
            quotient = value / divisor
            if not math.isclose(quotient, round(quotient), rel_tol=1e-9, abs_tol=1e-12):
                raise SchemaValidationError(f"{value} is not a multipleOf {divisor}", path=path)

    if isinstance(value, list):
        if "minItems" in schema and len(value) < schema["minItems"]:
            raise SchemaValidationError(
                f"array length {len(value)} is less than minItems {schema['minItems']}",
                path=path,
            )
        if "maxItems" in schema and len(value) > schema["maxItems"]:
            raise SchemaValidationError(
                f"array length {len(value)} exceeds maxItems {schema['maxItems']}",
                path=path,
            )
        if schema.get("uniqueItems"):
            for i, item in enumerate(value):
                for j in range(i + 1, len(value)):
                    if _json_equal(item, value[j]):
                        raise SchemaValidationError(
                            f"duplicate items at indices {i} and {j}",
                            path=path,
                        )
        prefix_items = schema.get("prefixItems")
        items_schema = schema.get("items")
        if isinstance(prefix_items, list):
            for idx, subschema in enumerate(prefix_items):
                if idx < len(value):
                    validate_json_schema(value[idx], subschema, path=f"{path}[{idx}]", root=root_schema)
            if items_schema is not None and len(value) > len(prefix_items):
                for idx in range(len(prefix_items), len(value)):
                    validate_json_schema(value[idx], items_schema, path=f"{path}[{idx}]", root=root_schema)
        elif isinstance(items_schema, list):
            for idx, subschema in enumerate(items_schema):
                if idx < len(value):
                    validate_json_schema(value[idx], subschema, path=f"{path}[{idx}]", root=root_schema)
        elif items_schema is not None:
            for idx, item in enumerate(value):
                validate_json_schema(item, items_schema, path=f"{path}[{idx}]", root=root_schema)

    if isinstance(value, dict):
        if "minProperties" in schema and len(value) < schema["minProperties"]:
            raise SchemaValidationError(
                f"object has {len(value)} properties, fewer than minProperties {schema['minProperties']}",
                path=path,
            )
        if "maxProperties" in schema and len(value) > schema["maxProperties"]:
            raise SchemaValidationError(
                f"object has {len(value)} properties, exceeding maxProperties {schema['maxProperties']}",
                path=path,
            )
        for key in schema.get("required", ()):
            if key not in value:
                raise SchemaValidationError(f"missing required property '{key}'", path=path)
        properties = schema.get("properties") or {}
        pattern_properties = schema.get("patternProperties") or {}
        compiled_patterns = [(re.compile(pat), sub) for pat, sub in pattern_properties.items()]
        matched_keys: set[str] = set()
        for key, prop_schema in properties.items():
            if key in value:
                matched_keys.add(key)
                validate_json_schema(value[key], prop_schema, path=f"{path}.{key}", root=root_schema)
        for key, item in value.items():
            for regex, sub_schema in compiled_patterns:
                if regex.search(key):
                    matched_keys.add(key)
                    validate_json_schema(item, sub_schema, path=f"{path}.{key}", root=root_schema)
        additional = schema.get("additionalProperties", True)
        if additional is False:
            extras = [k for k in value if k not in matched_keys]
            if extras:
                raise SchemaValidationError(
                    f"unexpected additional properties: {extras!r}",
                    path=path,
                )
        elif isinstance(additional, dict):
            for key, item in value.items():
                if key not in matched_keys:
                    validate_json_schema(item, additional, path=f"{path}.{key}", root=root_schema)

    if "allOf" in schema:
        for idx, subschema in enumerate(schema["allOf"]):
            validate_json_schema(value, subschema, path=f"{path}<allOf[{idx}]>", root=root_schema)

    if "anyOf" in schema:
        errors: list[str] = []
        for subschema in schema["anyOf"]:
            try:
                validate_json_schema(value, subschema, path=path, root=root_schema)
                break
            except SchemaValidationError as err:
                errors.append(str(err))
        else:
            raise SchemaValidationError(
                f"value did not match anyOf schema ({'; '.join(errors)})",
                path=path,
            )

    if "oneOf" in schema:
        matched = 0
        for subschema in schema["oneOf"]:
            try:
                validate_json_schema(value, subschema, path=path, root=root_schema)
                matched += 1
            except SchemaValidationError:
                pass
        if matched != 1:
            raise SchemaValidationError(
                f"value matched {matched} branches of oneOf (expected exactly 1)",
                path=path,
            )

    if "not" in schema:
        try:
            validate_json_schema(value, schema["not"], path=path, root=root_schema)
        except SchemaValidationError:
            pass
        else:
            raise SchemaValidationError("value must not match 'not' schema", path=path)


def _unwrap_mock_entry(entry: Any, model: str) -> Any:
    if (
        isinstance(entry, dict)
        and entry
        and set(entry.keys()) <= _ENVELOPE_KEYS
        and any(k in entry for k in ("output", "response", "text", "error"))
    ):
        expected_model = entry.get("model")
        if expected_model is not None and expected_model != model:
            raise AidashError(
                f"mock model mismatch: expected '{expected_model}', got '{model}'",
                code="MOCK_MODEL_MISMATCH",
            )
        if "error" in entry:
            raise AidashError(str(entry["error"]), code="MOCK_MODEL_ERROR")
        if "output" in entry:
            return entry["output"]
        if "response" in entry:
            return entry["response"]
        return entry["text"]
    return entry


def _consume_from_state(raw: str, parsed: Any, model: str, state: dict[str, Any]) -> Any:
    if state.get("raw") != raw:
        state["raw"] = raw
        state["index"] = 0
        state["by_model"] = {}
    if isinstance(parsed, list):
        idx = int(state.get("index", 0))
        if idx >= len(parsed):
            raise AidashError(
                f"mock model queue exhausted for model '{model}' (consumed {idx} of {len(parsed)})",
                code="MOCK_QUEUE_EXHAUSTED",
            )
        state["index"] = idx + 1
        return _unwrap_mock_entry(parsed[idx], model)
    if isinstance(parsed, dict):
        queue = parsed.get(model)
        if not isinstance(queue, list):
            raise AidashError(
                f"mock model queue exhausted: no mock responses configured for model '{model}'",
                code="MOCK_QUEUE_EXHAUSTED",
            )
        by_model = state.setdefault("by_model", {})
        idx = int(by_model.get(model, 0))
        if idx >= len(queue):
            raise AidashError(
                f"mock model queue exhausted for model '{model}' (consumed {idx} of {len(queue)})",
                code="MOCK_QUEUE_EXHAUSTED",
            )
        by_model[model] = idx + 1
        return _unwrap_mock_entry(queue[idx], model)
    raise AidashError(
        "AIDASH_SDK_MOCK_MODELS must be a JSON array or object mapping model names to arrays",
        code="INVALID_MOCK_CONFIG",
    )


def _consume_mock(raw: str, model: str) -> Any:
    if not raw.strip():
        raise AidashError("AIDASH_SDK_MOCK_MODELS is set but empty", code="INVALID_MOCK_CONFIG")
    try:
        parsed = json.loads(raw)
    except ValueError as err:
        raise AidashError(f"invalid AIDASH_SDK_MOCK_MODELS JSON: {err}", code="INVALID_MOCK_CONFIG") from err

    state_file = os.environ.get("AIDASH_SDK_MOCK_STATE_FILE")
    if not state_file:
        return _consume_from_state(raw, parsed, model, _MOCK_STATE)

    path = Path(state_file)
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("a+", encoding="utf-8") as handle:
        if fcntl is not None:
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX)
        handle.seek(0)
        existing = handle.read().strip()
        try:
            state = json.loads(existing) if existing else {}
        except ValueError:
            state = {}
        if not isinstance(state, dict):
            state = {}
        value = _consume_from_state(raw, parsed, model, state)
        handle.seek(0)
        handle.truncate()
        json.dump(state, handle)
        handle.flush()
        return value


def generate(
    model: str,
    input: Any,
    schema: dict[str, Any] | None = None,
    idempotency_key: str | None = None,
    *,
    node: str | None = None,
    instructions: str | None = None,
    max_output_tokens: int | None = None,
    retry_key: str | None = None,
    client: AppClient | None = None,
) -> Any:
    """Ask a named catalog-approved model one question with no tools or history (#1657).

    When `AIDASH_SDK_MOCK_MODELS` is set in the environment, consumes the next
    queued mock response deterministically with zero network access and validates
    it against `schema` when supplied.
    """
    if not model or not isinstance(model, str):
        raise AidashError("model name is required (there is no default model)", code="INVALID")
    if max_output_tokens is not None and (
        not _is_int(max_output_tokens) or max_output_tokens <= 0
    ):
        raise AidashError("max_output_tokens must be a positive integer", code="INVALID")

    mock_raw = os.environ.get("AIDASH_SDK_MOCK_MODELS")
    if mock_raw is not None:
        output = _consume_mock(mock_raw, model)
        if schema is not None:
            validate_json_schema(output, schema)
        return output

    c = client or get_client()
    gql_input: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        "model": model,
        "input": input,
    }
    if instructions is not None:
        gql_input["instructions"] = instructions
    if schema is not None:
        gql_input["schema"] = schema
    if max_output_tokens is not None:
        gql_input["maxOutputTokens"] = max_output_tokens
    effective_retry_key = retry_key if retry_key is not None else idempotency_key
    if effective_retry_key is not None:
        gql_input["retryKey"] = effective_retry_key
    result = c.graphql(
        _MUTATION_GENERATE_WITH_MODEL,
        {"input": gql_input},
        timeout=WAIT_TIMEOUT_SECONDS,
    )["generateWithModel"]
    if schema is not None:
        output = result.get("structuredOutput") if isinstance(result, dict) else None
        validate_json_schema(output, schema)
        return output
    if isinstance(result, dict):
        if result.get("structuredOutput") is not None:
            return result["structuredOutput"]
        if "text" in result:
            return result["text"]
    return result
