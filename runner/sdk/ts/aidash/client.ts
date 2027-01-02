/** Each request runs under the command's Egress identity. */
const DEFAULT_API = "http://api.aidash.internal";
const PRODUCT_DATA = [
  "tasks",
  "files",
  "members",
  "agents",
  "duties",
  "usage",
] as const;
type ProductData = (typeof PRODUCT_DATA)[number];

export class AidashError extends Error {
  constructor(
    readonly status: number,
    readonly details: unknown,
  ) {
    super(`HTTP ${status}`);
  }
}

const required = (value: string | undefined, name: string): string => {
  if (typeof value !== "string" || !value.trim() || value.includes("\0")) {
    throw new TypeError(`${name} is required`);
  }
  return value;
};

const version = (value: number): number => {
  if (!Number.isSafeInteger(value) || value < 1) {
    throw new TypeError("version must be a positive integer");
  }
  return value;
};

const segment = (value: string): string => {
  required(value, "path segment");
  if (value === "." || value === ".." || /[/\\%]/.test(value)) {
    throw new TypeError("expected one path segment");
  }
  return encodeURIComponent(value);
};

/** Read runner metadata separately from untrusted JSON on stdin. */
export const scriptContext = () => {
  return Object.freeze({
    workspace_id: required(
      Deno.env.get("AIDASH_WORKSPACE_ID"),
      "AIDASH_WORKSPACE_ID",
    ),
    operation_id: Deno.env.get("AIDASH_OPERATION_ID") ?? null,
    run_id: Deno.env.get("AIDASH_RUN_ID") ?? null,
  });
};
export type ScriptContext = ReturnType<typeof scriptContext>;

const recordData = (value: Record<string, unknown>) => {
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    throw new TypeError("Record data must be an object");
  }
  return value;
};

/** One invocation, one Workspace. Retry writes with the same key and payload. */
export class WorkspaceClient {
  readonly context = scriptContext();
  readonly #base: string;

  constructor() {
    const origin = (Deno.env.get("AIDASH_API_URL") ?? DEFAULT_API).replace(
      /\/+$/,
      "",
    );
    if (
      origin !== DEFAULT_API &&
      !/^https?:\/\/(?:127\.0\.0\.1|localhost|\[::1\])(?::[0-9]+)?$/.test(
        origin,
      )
    ) {
      throw new TypeError("expected the internal API or a loopback origin");
    }
    this.#base = `${origin}/api/workspaces/${segment(
      this.context.workspace_id,
    )}`;
  }

  async #fetch(path: string, options: RequestInit = {}, timeout = 60_000) {
    const response = await fetch(this.#base + path, {
      ...options,
      redirect: "error",
      signal: AbortSignal.timeout(timeout),
    });
    if (!response.ok) {
      const text = await response.text();
      let details: unknown;
      try {
        details = JSON.parse(text);
      } catch {
        details = text.slice(0, 500);
      }
      throw new AidashError(response.status, details);
    }
    return response;
  }

  async #request(
    method: "GET" | "POST" | "PATCH",
    path: string,
    body?: Record<string, unknown>,
    timeout?: number,
  ): Promise<unknown> {
    const headers = new Headers({ Accept: "application/json" });
    if (body) headers.set("Content-Type", "application/json");
    const response = await this.#fetch(
      path,
      {
        method,
        headers,
        body: JSON.stringify(body),
      },
      timeout,
    );
    return response.json();
  }

  readProduct(kind: ProductData) {
    if (!PRODUCT_DATA.includes(kind)) {
      throw new TypeError("unsupported product data");
    }
    return this.#request("GET", `/${kind}`);
  }

  task(taskId: string) {
    return this.#request("GET", `/tasks/${segment(taskId)}`);
  }

  artifacts(taskId: string) {
    return this.#request("GET", `/tasks/${segment(taskId)}/artifacts`);
  }

  /** Read the response body as a stream or call arrayBuffer() for all bytes. */
  artifactContent(artifactId: string, artifactVersion: number) {
    return this.#fetch(
      `/artifacts/${segment(artifactId)}/versions/${version(
        artifactVersion,
      )}/content`,
    );
  }

  collections() {
    return this.#request("GET", "/collections");
  }

  records(slug: string) {
    return this.#request("GET", `/collections/${segment(slug)}/records`);
  }

  /** Version zero means the Record must not yet exist. */
  createRecord(
    slug: string,
    data: Record<string, unknown>,
    options: { idempotencyKey: string },
  ) {
    return this.#request("POST", `/collections/${segment(slug)}/records`, {
      data: recordData(data),
      expected_version: 0,
      idempotency_key: required(options.idempotencyKey, "idempotency_key"),
    });
  }

  updateRecord(
    slug: string,
    recordId: string,
    patch: Record<string, unknown>,
    options: { expectedVersion: number; idempotencyKey: string },
  ) {
    return this.#request(
      "PATCH",
      `/collections/${segment(slug)}/records/${segment(recordId)}`,
      {
        patch: recordData(patch),
        expected_version: version(options.expectedVersion),
        idempotency_key: required(options.idempotencyKey, "idempotency_key"),
      },
    );
  }

  scripts() {
    return this.#request("GET", "/scripts");
  }

  invokeScript(
    scriptId: string,
    input: unknown,
    options: { version: string; idempotencyKey: string },
  ) {
    return this.#request(
      "POST",
      `/scripts/${segment(scriptId)}/invoke`,
      {
        version: required(options.version, "version"),
        input,
        idempotency_key: required(options.idempotencyKey, "idempotency_key"),
      },
      660_000,
    );
  }
}
