// Resumable uploads (tus 1.0, ADR 0168). Every file a person sends, whatever
// its size, goes to its Workspace's `uploads` route in parts; a consumer
// endpoint then takes the finished upload by its id.
import { sha256 } from "@noble/hashes/sha2.js";
import {
  Upload,
  type HttpRequest,
  type HttpResponse,
  type HttpStack,
} from "tus-js-client";
import { path } from "./api/client";
import { ApiError, sessionFetch } from "./transport";

/**
 * One PATCH body. The server accepts up to 16 MiB, which protects its memory;
 * a smaller part keeps progress moving and a retry short.
 */
const PART_BYTES = 8 * 1024 * 1024;
/** How much of a file is hashed at once, so hashing never holds it whole. */
const HASH_BYTES = 4 * 1024 * 1024;

/** The SHA-256 the server checks the assembled upload against. */
const hashUpload = async (file: Blob): Promise<string> => {
  const state = sha256.create();
  for (let offset = 0; offset < file.size; offset += HASH_BYTES) {
    const chunk = await file.slice(offset, offset + HASH_BYTES).arrayBuffer();
    state.update(new Uint8Array(chunk));
  }
  return Array.from(state.digest(), (byte) =>
    byte.toString(16).padStart(2, "0"),
  ).join("");
};

/** The upload id is the last segment of the upload's URL. */
const uploadId = (url: string | null): string => {
  const id = url ? new URL(url, window.location.origin).pathname : "";
  const match = /^\/api\/workspaces\/[^/]+\/uploads\/([0-9a-f-]{36})$/i.exec(
    id,
  );
  if (!match) throw new Error("Upload did not return its location");
  return match[1];
};

class SessionResponse implements HttpResponse {
  constructor(
    private readonly response: Response,
    private readonly body: string,
  ) {}
  getStatus() {
    return this.response.status;
  }
  getHeader(header: string) {
    return this.response.headers.get(header) ?? undefined;
  }
  getBody() {
    return this.body;
  }
  getUnderlyingObject() {
    return this.response;
  }
}

/**
 * Sends tus requests through the dashboard's own transport, so they carry the
 * session or desktop credential and the CSRF token like every other API
 * request.
 */
class SessionRequest implements HttpRequest {
  private readonly headers: Record<string, string> = {};
  private readonly controller = new AbortController();
  constructor(
    private readonly method: string,
    private readonly url: string,
  ) {}
  getMethod() {
    return this.method;
  }
  getURL() {
    return this.url;
  }
  setHeader(header: string, value: string) {
    this.headers[header] = value;
  }
  getHeader(header: string) {
    return this.headers[header];
  }
  // fetch reports no upload progress; parts complete one by one instead.
  setProgressHandler() {}
  async send(body: Blob | null = null): Promise<HttpResponse> {
    const url = new URL(this.url, window.location.origin);
    const response = await sessionFetch(`${url.pathname}${url.search}`, {
      method: this.method,
      headers: this.headers,
      body,
      signal: this.controller.signal,
    });
    // tus-js-client falls back to POST on a failed HEAD. Only a missing
    // upload warrants a new transfer. Retry transport failures on this URL.
    if (
      this.method === "HEAD" &&
      !response.ok &&
      response.status !== 404 &&
      response.status !== 410
    )
      throw new ApiError("Cannot resume upload", response.status, {
        responseReceived: true,
      });
    const text =
      this.method === "HEAD" ? "" : await response.text().catch(() => "");
    return new SessionResponse(response, text);
  }
  async abort() {
    this.controller.abort();
  }
  getUnderlyingObject() {
    return this.controller;
  }
}

class SessionStack implements HttpStack {
  createRequest(method: string, url: string) {
    return new SessionRequest(method, url);
  }
  getName() {
    return "aidash-session";
  }
}

type UploadProgress = (sent: number, total: number) => void;

/** How long to wait before asking again whether an upload is assembled. */
const ASSEMBLY_POLL_MS = 2000;
/** Server errors in a row after which waiting for an assembly stops. */
const ASSEMBLY_SERVER_TRIES = 5;
/** 409 codes that clear by asking again. */
const PASSING_CONFLICT =
  /\b(?:UPLOAD_ASSEMBLING|UPLOAD_BUSY|UPLOAD_RESERVATION_CHANGED|BLOB_DELETING)\b/;

/**
 * Waits until the server assembled every part of upload `id` into one file
 * and checked its SHA-256 (ADR 0168). A large file takes longer than one
 * request: an empty PATCH at the end waits for it a while and answers 204
 * once it is done, or 409 `UPLOAD_ASSEMBLING` while it is still being
 * assembled. That has no overall limit, as the assembly itself always ends;
 * any other refusal, such as `STORAGE_QUOTA`, is reported at once.
 */
const whenAssembled = async (workspace: string, id: string, length: number) => {
  const url = path`/api/workspaces/${workspace}/uploads/${id}`;
  let failures = 0;
  for (;;) {
    const response = await sessionFetch(url, {
      method: "PATCH",
      headers: {
        "Tus-Resumable": "1.0.0",
        "Content-Type": "application/offset+octet-stream",
        "Upload-Offset": String(length),
      },
    });
    if (response.status === 204) return;
    const text = await response.text().catch(() => "");
    // Still assembling, held by another request, a lease that changed hands,
    // or the request rate.
    const waiting =
      response.status === 429 ||
      (response.status === 409 && PASSING_CONFLICT.test(text));
    // A passing server error is tried a few times, not for ever.
    const passing =
      response.status >= 500 && ++failures < ASSEMBLY_SERVER_TRIES;
    if (waiting || passing) {
      if (waiting) failures = 0;
      await new Promise((resolve) => setTimeout(resolve, ASSEMBLY_POLL_MS));
      continue;
    }
    // Anything else, such as STORAGE_QUOTA, will not clear by asking again.
    throw new ApiError(
      response.status === 404
        ? "The upload is gone: it expired or its bytes did not match their SHA-256. Send the file again."
        : text || `Upload failed (${response.status})`,
      response.status,
      { responseReceived: true },
    );
  }
};

/** Whose upload it is. A transfer resumes only for the same person there. */
export type UploadOwner = { workspace: string; identity: string };

/**
 * Uploads `file` and resolves with its upload id once every byte arrived and
 * the server assembled it and checked its SHA-256. An interrupted upload of
 * the same file in this browser resumes where it stopped.
 */
export const uploadFile = async (
  owner: UploadOwner,
  file: File,
  onProgress?: UploadProgress,
): Promise<string> => {
  const upload = await sendFile(owner, file, onProgress);
  const id = uploadId(upload.url);
  await whenAssembled(owner.workspace, id, file.size);
  // tus considers a full HEAD offset successful even while the server is
  // assembling. Keep the resume URL through that wait and forget only this URL.
  for (const previous of await upload.findPreviousUploads()) {
    if (previous.uploadUrl === upload.url)
      await upload.options.urlStorage?.removeUpload(previous.urlStorageKey);
  }
  return id;
};

/** Sends every byte of `file` (tus 1.0) and returns the transfer for assembly. */
const sendFile = async (
  { workspace, identity }: UploadOwner,
  file: File,
  onProgress?: UploadProgress,
): Promise<Upload> => {
  const digest = await hashUpload(file);
  return new Promise<Upload>((resolve, reject) => {
    const upload = new Upload(file, {
      endpoint: new URL(
        path`/api/workspaces/${workspace}/uploads`,
        window.location.origin,
      ).toString(),
      chunkSize: PART_BYTES,
      retryDelays: [0, 1000, 3000, 5000, 10000],
      metadata: { filename: file.name, filetype: file.type, sha256: digest },
      // One person's resumable upload of this exact file in this Workspace.
      fingerprint: async () =>
        `aidash-upload:${workspace}:${identity}:${digest}:${file.size}:${file.name}`,
      storeFingerprintForResuming: true,
      removeFingerprintOnSuccess: false,
      httpStack: new SessionStack(),
      // A refused rate (429) clears with time, so it is retried like a
      // dropped connection; other client errors are not.
      onShouldRetry: (error) => {
        const response = error.originalResponse;
        const status =
          response?.getStatus() ??
          (error.causingError instanceof ApiError
            ? error.causingError.status
            : 0);
        if (status === 409) {
          return (
            PASSING_CONFLICT.test(response?.getBody() ?? "") ||
            /\bUPLOAD_OFFSET_MISMATCH\b/.test(response?.getBody() ?? "")
          );
        }
        return (
          status === 429 || status === 423 || !(status >= 400 && status < 500)
        );
      },
      onProgress: onProgress ?? null,
      onError: reject,
      onSuccess: () => resolve(upload),
    });
    upload.findPreviousUploads().then((previous) => {
      if (previous.length) upload.resumeFromPreviousUpload(previous[0]);
      upload.start();
    }, reject);
  });
};

/**
 * Sends `request` again while the server refuses the request rate (429),
 * waiting as long as it asks. Adding a folder sends several per file.
 */
export const whenRateAllows = async <T>(
  request: () => Promise<T>,
  attempts = 30,
): Promise<T> => {
  for (let attempt = 1; ; attempt++) {
    try {
      return await request();
    } catch (error) {
      if (
        !(error instanceof ApiError) ||
        error.status !== 429 ||
        attempt >= attempts
      )
        throw error;
      await new Promise((resolve) =>
        setTimeout(resolve, (error.retryAfter ?? 1) * 1000),
      );
    }
  }
};
