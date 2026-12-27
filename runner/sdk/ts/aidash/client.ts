/**
 * Thin fetch-based HTTP client, JSON Schema validator, and deterministic mock
 * queue for the Aidash App API (`/api/app`).
 *
 * Environment variables are read lazily inside method calls so importing
 * `aidash` inside a `pure` TypeScript Script tool requires zero Deno permissions.
 */

import type {
  AppClientOptions,
  GraphQLErrorEntry,
  JsonSchema,
} from "./types.ts";

/** Default internal App API base URL inside Execution Pods. */
export const DEFAULT_API_URL = "http://api.aidash.internal/";

const ENVELOPE_KEYS = new Set(["model", "output", "response", "text", "error"]);

const mockState: {
  raw: string | null;
  index: number;
  byModel: Record<string, number>;
} = {
  raw: null,
  index: 0,
  byModel: {},
};

/** Error raised when an Aidash App API or SDK call fails. */
export class AidashError extends Error {
  readonly code?: string;
  readonly details?: unknown;
  readonly status?: number;

  constructor(
    message: string,
    options?: { code?: string; details?: unknown; status?: number },
  ) {
    super(message);
    this.name = "AidashError";
    this.code = options?.code;
    this.details = options?.details;
    this.status = options?.status;
  }
}

/** Error raised when a GraphQL response contains errors. */
export class GraphQLError extends AidashError {
  readonly errors: GraphQLErrorEntry[];

  constructor(errors: GraphQLErrorEntry[], status = 200) {
    const first = errors[0] ?? {};
    const message = String(first.message ?? "GraphQL request failed");
    super(message, {
      code:
        first.extensions?.code !== undefined
          ? String(first.extensions.code)
          : undefined,
      details: first.extensions?.details,
      status,
    });
    this.name = "GraphQLError";
    this.errors = errors;
  }
}

/** Error raised when a value does not conform to its JSON Schema. */
export class SchemaValidationError extends AidashError {
  readonly path: string;

  constructor(message: string, path = "$") {
    super(`${path}: ${message}`, { code: "SCHEMA_VALIDATION_FAILED" });
    this.name = "SchemaValidationError";
    this.path = path;
  }
}

function getEnv(name: string): string | undefined {
  const value = Deno.env.get(name);
  return value && value.length > 0 ? value : undefined;
}

function isPlainObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isFiniteNumber(value: unknown): value is number {
  return typeof value === "number" && Number.isFinite(value);
}

function jsonEqual(left: unknown, right: unknown): boolean {
  if (typeof left !== typeof right) {
    return false;
  }
  if (left === null || right === null || typeof left !== "object") {
    return left === right;
  }
  if (Array.isArray(left) && Array.isArray(right)) {
    return (
      left.length === right.length &&
      left.every((item, idx) => jsonEqual(item, right[idx]))
    );
  }
  if (Array.isArray(left) !== Array.isArray(right)) {
    return false;
  }
  const lObj = left as Record<string, unknown>;
  const rObj = right as Record<string, unknown>;
  const lKeys = Object.keys(lObj);
  const rKeys = Object.keys(rObj);
  if (lKeys.length !== rKeys.length) {
    return false;
  }
  return lKeys.every(
    (key) =>
      Object.prototype.hasOwnProperty.call(rObj, key) &&
      jsonEqual(lObj[key], rObj[key]),
  );
}

function matchesType(value: unknown, expected: string): boolean {
  switch (expected) {
    case "object":
      return isPlainObject(value);
    case "array":
      return Array.isArray(value);
    case "string":
      return typeof value === "string";
    case "integer":
      return isFiniteNumber(value) && Number.isInteger(value);
    case "number":
      return isFiniteNumber(value);
    case "boolean":
      return typeof value === "boolean";
    case "null":
      return value === null;
    default:
      throw new SchemaValidationError(`unsupported schema type '${expected}'`);
  }
}

function resolveRef(
  ref: string,
  root: Record<string, unknown>,
  path: string,
): JsonSchema {
  if (ref === "#") {
    return root;
  }
  if (!ref.startsWith("#/")) {
    throw new SchemaValidationError(`unsupported external $ref '${ref}'`, path);
  }
  let current: unknown = root;
  for (const rawToken of ref.slice(2).split("/")) {
    const token = rawToken.replace(/~1/g, "/").replace(/~0/g, "~");
    if (
      isPlainObject(current) &&
      Object.prototype.hasOwnProperty.call(current, token)
    ) {
      current = current[token];
    } else if (Array.isArray(current)) {
      const idx = Number(token);
      if (!Number.isInteger(idx) || idx < 0 || idx >= current.length) {
        throw new SchemaValidationError(`unresolvable $ref '${ref}'`, path);
      }
      current = current[idx];
    } else {
      throw new SchemaValidationError(`unresolvable $ref '${ref}'`, path);
    }
  }
  if (typeof current !== "boolean" && !isPlainObject(current)) {
    throw new SchemaValidationError(
      `$ref '${ref}' did not resolve to a schema`,
      path,
    );
  }
  return current;
}

/**
 * Validate a JSON value against a JSON Schema subset with zero external deps.
 */
export function validateJsonSchema(
  value: unknown,
  schema: JsonSchema,
  path = "$",
  root?: Record<string, unknown>,
): void {
  if (typeof schema === "boolean") {
    if (!schema) {
      throw new SchemaValidationError("value rejected by false schema", path);
    }
    return;
  }
  if (!isPlainObject(schema)) {
    throw new SchemaValidationError(
      "schema must be an object or boolean",
      path,
    );
  }
  const rootSchema = root ?? schema;

  if (typeof schema.$ref === "string") {
    validateJsonSchema(
      value,
      resolveRef(schema.$ref, rootSchema, path),
      path,
      rootSchema,
    );
  }

  if (
    Object.prototype.hasOwnProperty.call(schema, "const") &&
    !jsonEqual(value, schema.const)
  ) {
    throw new SchemaValidationError(
      `expected constant ${JSON.stringify(schema.const)}, got ${JSON.stringify(
        value,
      )}`,
      path,
    );
  }

  if (Array.isArray(schema.enum)) {
    if (!schema.enum.some((choice) => jsonEqual(value, choice))) {
      throw new SchemaValidationError(
        `value ${JSON.stringify(value)} is not in enum ${JSON.stringify(
          schema.enum,
        )}`,
        path,
      );
    }
  }

  if (schema.type !== undefined) {
    if (Array.isArray(schema.type)) {
      if (!schema.type.some((t) => matchesType(value, String(t)))) {
        throw new SchemaValidationError(
          `expected one of types ${JSON.stringify(schema.type)}`,
          path,
        );
      }
    } else if (!matchesType(value, String(schema.type))) {
      throw new SchemaValidationError(
        `expected type '${String(schema.type)}'`,
        path,
      );
    }
  }

  if (typeof value === "string") {
    const codePointLength = Array.from(value).length;
    if (
      typeof schema.minLength === "number" &&
      codePointLength < schema.minLength
    ) {
      throw new SchemaValidationError(
        `string length ${codePointLength} is less than minLength ${schema.minLength}`,
        path,
      );
    }
    if (
      typeof schema.maxLength === "number" &&
      codePointLength > schema.maxLength
    ) {
      throw new SchemaValidationError(
        `string length ${codePointLength} exceeds maxLength ${schema.maxLength}`,
        path,
      );
    }
    if (
      typeof schema.pattern === "string" &&
      !new RegExp(schema.pattern).test(value)
    ) {
      throw new SchemaValidationError(
        `string ${JSON.stringify(value)} does not match pattern ${JSON.stringify(
          schema.pattern,
        )}`,
        path,
      );
    }
  }

  if (isFiniteNumber(value)) {
    if (typeof schema.minimum === "number" && value < schema.minimum) {
      throw new SchemaValidationError(
        `${value} < minimum ${schema.minimum}`,
        path,
      );
    }
    if (typeof schema.maximum === "number" && value > schema.maximum) {
      throw new SchemaValidationError(
        `${value} > maximum ${schema.maximum}`,
        path,
      );
    }
    if (schema.exclusiveMinimum !== undefined) {
      if (typeof schema.exclusiveMinimum === "boolean") {
        if (
          schema.exclusiveMinimum &&
          typeof schema.minimum === "number" &&
          value <= schema.minimum
        ) {
          throw new SchemaValidationError(
            `${value} <= minimum ${schema.minimum}`,
            path,
          );
        }
      } else if (
        typeof schema.exclusiveMinimum === "number" &&
        value <= schema.exclusiveMinimum
      ) {
        throw new SchemaValidationError(
          `${value} <= exclusiveMinimum ${schema.exclusiveMinimum}`,
          path,
        );
      }
    }
    if (schema.exclusiveMaximum !== undefined) {
      if (typeof schema.exclusiveMaximum === "boolean") {
        if (
          schema.exclusiveMaximum &&
          typeof schema.maximum === "number" &&
          value >= schema.maximum
        ) {
          throw new SchemaValidationError(
            `${value} >= maximum ${schema.maximum}`,
            path,
          );
        }
      } else if (
        typeof schema.exclusiveMaximum === "number" &&
        value >= schema.exclusiveMaximum
      ) {
        throw new SchemaValidationError(
          `${value} >= exclusiveMaximum ${schema.exclusiveMaximum}`,
          path,
        );
      }
    }
    if (schema.multipleOf !== undefined) {
      const divisor = schema.multipleOf;
      if (!isFiniteNumber(divisor) || divisor <= 0) {
        throw new SchemaValidationError(
          "multipleOf must be a positive number",
          path,
        );
      }
      const q = value / divisor;
      if (Math.abs(q - Math.round(q)) > 1e-9 * Math.max(1, Math.abs(q))) {
        throw new SchemaValidationError(
          `${value} is not a multipleOf ${divisor}`,
          path,
        );
      }
    }
  }

  if (Array.isArray(value)) {
    if (typeof schema.minItems === "number" && value.length < schema.minItems) {
      throw new SchemaValidationError(
        `array length ${value.length} is less than minItems ${schema.minItems}`,
        path,
      );
    }
    if (typeof schema.maxItems === "number" && value.length > schema.maxItems) {
      throw new SchemaValidationError(
        `array length ${value.length} exceeds maxItems ${schema.maxItems}`,
        path,
      );
    }
    if (schema.uniqueItems === true) {
      for (let i = 0; i < value.length; i++) {
        for (let j = i + 1; j < value.length; j++) {
          if (jsonEqual(value[i], value[j])) {
            throw new SchemaValidationError(
              `duplicate items at indices ${i} and ${j}`,
              path,
            );
          }
        }
      }
    }
    if (Array.isArray(schema.prefixItems)) {
      for (
        let idx = 0;
        idx < schema.prefixItems.length && idx < value.length;
        idx++
      ) {
        validateJsonSchema(
          value[idx],
          schema.prefixItems[idx] as JsonSchema,
          `${path}[${idx}]`,
          rootSchema,
        );
      }
      if (schema.items !== undefined) {
        for (let idx = schema.prefixItems.length; idx < value.length; idx++) {
          validateJsonSchema(
            value[idx],
            schema.items as JsonSchema,
            `${path}[${idx}]`,
            rootSchema,
          );
        }
      }
    } else if (Array.isArray(schema.items)) {
      for (
        let idx = 0;
        idx < schema.items.length && idx < value.length;
        idx++
      ) {
        validateJsonSchema(
          value[idx],
          schema.items[idx] as JsonSchema,
          `${path}[${idx}]`,
          rootSchema,
        );
      }
    } else if (schema.items !== undefined) {
      for (let idx = 0; idx < value.length; idx++) {
        validateJsonSchema(
          value[idx],
          schema.items as JsonSchema,
          `${path}[${idx}]`,
          rootSchema,
        );
      }
    }
  }

  if (isPlainObject(value)) {
    const keys = Object.keys(value);
    if (
      typeof schema.minProperties === "number" &&
      keys.length < schema.minProperties
    ) {
      throw new SchemaValidationError(
        `object has ${keys.length} properties, fewer than minProperties ${schema.minProperties}`,
        path,
      );
    }
    if (
      typeof schema.maxProperties === "number" &&
      keys.length > schema.maxProperties
    ) {
      throw new SchemaValidationError(
        `object has ${keys.length} properties, exceeding maxProperties ${schema.maxProperties}`,
        path,
      );
    }
    if (Array.isArray(schema.required)) {
      for (const reqKey of schema.required) {
        const key = String(reqKey);
        if (!Object.prototype.hasOwnProperty.call(value, key)) {
          throw new SchemaValidationError(
            `missing required property '${key}'`,
            path,
          );
        }
      }
    }
    const properties = isPlainObject(schema.properties)
      ? schema.properties
      : {};
    const patternProperties = isPlainObject(schema.patternProperties)
      ? Object.entries(schema.patternProperties).map(
          ([pat, sub]) => [new RegExp(pat), sub as JsonSchema] as const,
        )
      : [];
    const matchedKeys = new Set<string>();
    for (const [key, propSchema] of Object.entries(properties)) {
      if (Object.prototype.hasOwnProperty.call(value, key)) {
        matchedKeys.add(key);
        validateJsonSchema(
          value[key],
          propSchema as JsonSchema,
          `${path}.${key}`,
          rootSchema,
        );
      }
    }
    for (const key of keys) {
      for (const [regex, subSchema] of patternProperties) {
        if (regex.test(key)) {
          matchedKeys.add(key);
          validateJsonSchema(
            value[key],
            subSchema,
            `${path}.${key}`,
            rootSchema,
          );
        }
      }
    }
    if (schema.additionalProperties === false) {
      const extras = keys.filter((key) => !matchedKeys.has(key));
      if (extras.length > 0) {
        throw new SchemaValidationError(
          `unexpected additional properties: ${JSON.stringify(extras)}`,
          path,
        );
      }
    } else if (isPlainObject(schema.additionalProperties)) {
      for (const key of keys) {
        if (!matchedKeys.has(key)) {
          validateJsonSchema(
            value[key],
            schema.additionalProperties as JsonSchema,
            `${path}.${key}`,
            rootSchema,
          );
        }
      }
    }
  }

  if (Array.isArray(schema.allOf)) {
    schema.allOf.forEach((sub, idx) =>
      validateJsonSchema(
        value,
        sub as JsonSchema,
        `${path}<allOf[${idx}]>`,
        rootSchema,
      ),
    );
  }

  if (Array.isArray(schema.anyOf)) {
    const errs: string[] = [];
    let matched = false;
    for (const sub of schema.anyOf) {
      try {
        validateJsonSchema(value, sub as JsonSchema, path, rootSchema);
        matched = true;
        break;
      } catch (err) {
        errs.push(err instanceof Error ? err.message : String(err));
      }
    }
    if (!matched) {
      throw new SchemaValidationError(
        `value did not match anyOf schema (${errs.join("; ")})`,
        path,
      );
    }
  }

  if (Array.isArray(schema.oneOf)) {
    let matched = 0;
    for (const sub of schema.oneOf) {
      try {
        validateJsonSchema(value, sub as JsonSchema, path, rootSchema);
        matched++;
      } catch {
        // branch did not match
      }
    }
    if (matched !== 1) {
      throw new SchemaValidationError(
        `value matched ${matched} branches of oneOf (expected exactly 1)`,
        path,
      );
    }
  }

  if (schema.not !== undefined) {
    let matched = false;
    try {
      validateJsonSchema(value, schema.not as JsonSchema, path, rootSchema);
      matched = true;
    } catch {
      matched = false;
    }
    if (matched) {
      throw new SchemaValidationError(
        "value must not match 'not' schema",
        path,
      );
    }
  }
}

function unwrapMockEntry(entry: unknown, model: string): unknown {
  if (isPlainObject(entry)) {
    const keys = Object.keys(entry);
    const isEnvelope =
      keys.length > 0 &&
      keys.every((k) => ENVELOPE_KEYS.has(k)) &&
      keys.some(
        (k) =>
          k === "output" || k === "response" || k === "text" || k === "error",
      );
    if (isEnvelope) {
      if (entry.model !== undefined && entry.model !== model) {
        throw new AidashError(
          `mock model mismatch: expected '${String(entry.model)}', got '${model}'`,
          { code: "MOCK_MODEL_MISMATCH" },
        );
      }
      if (Object.prototype.hasOwnProperty.call(entry, "error")) {
        throw new AidashError(String(entry.error), {
          code: "MOCK_MODEL_ERROR",
        });
      }
      if (Object.prototype.hasOwnProperty.call(entry, "output")) {
        return entry.output;
      }
      if (Object.prototype.hasOwnProperty.call(entry, "response")) {
        return entry.response;
      }
      return entry.text;
    }
  }
  return entry;
}

/**
 * Check `AIDASH_SDK_MOCK_MODELS` and, if set, consume the next queued mock
 * response deterministically with zero network access. Returns `{ mocked: false }`
 * when the env var is unset.
 */
export function tryConsumeMockModel(
  model: string,
): { mocked: false } | { mocked: true; value: unknown } {
  const raw = Deno.env.get("AIDASH_SDK_MOCK_MODELS");
  if (raw === undefined) {
    return { mocked: false };
  }
  if (!raw.trim()) {
    throw new AidashError("AIDASH_SDK_MOCK_MODELS is set but empty", {
      code: "INVALID_MOCK_CONFIG",
    });
  }
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch (err) {
    throw new AidashError(
      `invalid AIDASH_SDK_MOCK_MODELS JSON: ${
        err instanceof Error ? err.message : String(err)
      }`,
      { code: "INVALID_MOCK_CONFIG" },
    );
  }
  if (mockState.raw !== raw) {
    mockState.raw = raw;
    mockState.index = 0;
    mockState.byModel = {};
  }
  if (Array.isArray(parsed)) {
    const idx = mockState.index;
    if (idx >= parsed.length) {
      throw new AidashError(
        `mock model queue exhausted for model '${model}' (consumed ${idx} of ${parsed.length})`,
        { code: "MOCK_QUEUE_EXHAUSTED" },
      );
    }
    mockState.index = idx + 1;
    return { mocked: true, value: unwrapMockEntry(parsed[idx], model) };
  }
  if (isPlainObject(parsed)) {
    const queue = parsed[model];
    if (!Array.isArray(queue)) {
      throw new AidashError(
        `mock model queue exhausted: no mock responses configured for model '${model}'`,
        { code: "MOCK_QUEUE_EXHAUSTED" },
      );
    }
    const idx = mockState.byModel[model] ?? 0;
    if (idx >= queue.length) {
      throw new AidashError(
        `mock model queue exhausted for model '${model}' (consumed ${idx} of ${queue.length})`,
        { code: "MOCK_QUEUE_EXHAUSTED" },
      );
    }
    mockState.byModel[model] = idx + 1;
    return { mocked: true, value: unwrapMockEntry(queue[idx], model) };
  }
  throw new AidashError(
    "AIDASH_SDK_MOCK_MODELS must be a JSON array or object mapping model names to arrays",
    { code: "INVALID_MOCK_CONFIG" },
  );
}

/** Thin fetch-based client for the Aidash App API. */
export class AppClient {
  readonly #apiUrl?: string;
  readonly #token?: string;
  readonly #node?: string;

  constructor(options: AppClientOptions = {}) {
    this.#apiUrl = options.apiUrl;
    this.#token = options.token;
    this.#node = options.node;
  }

  get apiUrl(): string {
    const raw = this.#apiUrl ?? getEnv("AIDASH_API_URL") ?? DEFAULT_API_URL;
    return raw.replace(/\/+$/, "");
  }

  get token(): string | undefined {
    return this.#token ?? getEnv("AIDASH_APP_TOKEN");
  }

  get defaultNode(): string | undefined {
    return this.#node ?? getEnv("AIDASH_NODE");
  }

  resolveNode(node: string | undefined, required: true): string;
  resolveNode(node: string | undefined, required?: false): string | undefined;
  resolveNode(node: string | undefined, required = false): string | undefined {
    const resolved = node ?? this.defaultNode;
    if (required && !resolved) {
      throw new AidashError("node is required (pass node or set AIDASH_NODE)", {
        code: "INVALID",
      });
    }
    return resolved;
  }

  #headers(extra?: Record<string, string>): Record<string, string> {
    const headers: Record<string, string> = {};
    const token = this.token;
    if (token) {
      headers["Authorization"] = `Bearer ${token}`;
    }
    if (extra) {
      Object.assign(headers, extra);
    }
    return headers;
  }

  /** Execute a GraphQL query or mutation against `POST /api/app`. */
  async graphql<T = Record<string, unknown>>(
    query: string,
    variables?: Record<string, unknown>,
  ): Promise<T> {
    const payload: Record<string, unknown> = { query };
    if (variables !== undefined) {
      const cleaned: Record<string, unknown> = {};
      for (const [k, v] of Object.entries(variables)) {
        if (v !== undefined) {
          cleaned[k] = v;
        }
      }
      payload.variables = cleaned;
    }
    const url = `${this.apiUrl}/api/app`;
    let response: Response;
    try {
      response = await fetch(url, {
        method: "POST",
        headers: this.#headers({
          "Content-Type": "application/json",
          Accept: "application/json",
        }),
        body: JSON.stringify(payload),
      });
    } catch (err) {
      throw new AidashError(
        `network error calling ${url}: ${
          err instanceof Error ? err.message : String(err)
        }`,
        { code: "NETWORK_ERROR" },
      );
    }

    const rawText = await response.text();
    let decoded: unknown;
    try {
      decoded = rawText ? JSON.parse(rawText) : {};
    } catch (err) {
      if (!response.ok) {
        throw new AidashError(
          `HTTP ${response.status} from ${url}: ${rawText.slice(0, 500)}`,
          { status: response.status },
        );
      }
      throw new AidashError(
        `invalid JSON in App API response: ${
          err instanceof Error ? err.message : String(err)
        }`,
        { code: "INVALID_RESPONSE", status: response.status },
      );
    }

    if (!response.ok) {
      if (
        isPlainObject(decoded) &&
        Array.isArray(decoded.errors) &&
        decoded.errors.length > 0
      ) {
        throw new GraphQLError(
          decoded.errors as GraphQLErrorEntry[],
          response.status,
        );
      }
      const message =
        isPlainObject(decoded) && decoded.error
          ? `HTTP ${response.status} from ${url}: ${String(decoded.error)}`
          : `HTTP ${response.status} from ${url}`;
      throw new AidashError(message, { status: response.status });
    }

    if (!isPlainObject(decoded)) {
      throw new AidashError("App API GraphQL response must be a JSON object", {
        code: "INVALID_RESPONSE",
        status: response.status,
      });
    }
    if (Array.isArray(decoded.errors) && decoded.errors.length > 0) {
      throw new GraphQLError(
        decoded.errors as GraphQLErrorEntry[],
        response.status,
      );
    }
    if (!isPlainObject(decoded.data)) {
      throw new AidashError(
        "App API GraphQL response is missing a data object",
        { code: "INVALID_RESPONSE", status: response.status },
      );
    }
    return decoded.data as T;
  }

  /** Fetch a read-only content endpoint as a `Response`. */
  async getContentResponse(
    path: string,
    params?: Record<string, string | undefined>,
  ): Promise<Response> {
    const normalized = path.startsWith("/") ? path : `/${path}`;
    const url = new URL(`${this.apiUrl}${normalized}`);
    if (params) {
      for (const [k, v] of Object.entries(params)) {
        if (v !== undefined) {
          url.searchParams.set(k, v);
        }
      }
    }
    let response: Response;
    try {
      response = await fetch(url.toString(), {
        method: "GET",
        headers: this.#headers(),
      });
    } catch (err) {
      throw new AidashError(
        `network error calling ${url.toString()}: ${
          err instanceof Error ? err.message : String(err)
        }`,
        { code: "NETWORK_ERROR" },
      );
    }
    if (!response.ok) {
      const text = await response.text();
      throw new AidashError(
        `HTTP ${response.status} from ${url.toString()}${
          text ? `: ${text.slice(0, 500)}` : ""
        }`,
        { status: response.status },
      );
    }
    return response;
  }
}

/** Create an `AppClient` bound to current environment variables. */
export function getClient(options?: AppClientOptions): AppClient {
  return new AppClient(options);
}
