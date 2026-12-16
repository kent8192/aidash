import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import type { RequestDriveMutation } from "./generated/models/requestDriveMutation";
import type { RequestDriveUploadSpec } from "./generated/models/requestDriveUploadSpec";
import { EmbeddingRetryNotice } from "./embedding-retry";
import { driveAnswer, type EmbeddingRetry } from "./embedding-retry-model";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { Alert, Hint, Loading, RowList } from "./components/patterns";
import { uploadFile } from "./uploads";
import {
  FILE_PREVIEW_BYTE_LIMIT,
  FilePreviewRenderer,
  type FilePreviewVersion,
} from "./file-preview";
import { resolveRelativeFilePath } from "./file-preview/relative-path";
import {
  ApiError,
  apiFetch,
  authenticatedFetch,
  transportGeneration,
} from "./transport";
import { desktopAvailable } from "./desktop";
import { Field, Modal, Panel, useI18n } from "./ui";

type DriveFile = {
  path: string;
  size: number;
  media_type: string;
  added_in_version: number;
};

type DriveView = {
  drive: { closed: boolean; head: number };
  files: DriveFile[];
  versions: { version: number; author: string; created_at: string }[];
  trash: { id: string; path: string; expires_at: string }[];
  drive_bytes: number;
  scratch_capacity_bytes: number | null;
  scratch_bytes: number | null;
  can_write: boolean;
  can_administer: boolean;
  next_after: string | null;
  index_progress?: {
    version: number;
    prepared: number;
    total: number;
  }[];
  index_retries?: {
    id: string;
    version: number;
    path: string | null;
    retry: EmbeddingRetry;
  }[];
  index_confirmations: {
    id: string;
    version: number;
    estimated_micros: number;
  }[];
  /** Why a listed file is or is not indexed, such as waiting for a Runner. */
  index_states?: {
    path: string;
    state: "indexed" | "waiting" | "not_indexed";
    reason: string | null;
  }[];
};

type Publication =
  | { status: "published" }
  | { status: "conflict"; paths: string[] };

type FilePublication =
  | Extract<RequestDriveMutation, { action: "restore" }>
  | RequestDriveUploadSpec;

function readPublication(reply: unknown): Publication {
  if (reply && typeof reply === "object" && "status" in reply) {
    if (
      reply.status === "published" &&
      "version" in reply &&
      reply.version &&
      typeof reply.version === "object" &&
      "version" in reply.version &&
      Number.isSafeInteger(reply.version.version)
    )
      return { status: "published" };
    if (
      reply.status === "conflict" &&
      "paths" in reply &&
      Array.isArray(reply.paths) &&
      reply.paths.every((path) => typeof path === "string")
    )
      return { status: "conflict", paths: reply.paths };
  }
  throw new Error("Incomplete Drive publication response");
}

function refusedPublication(reason: unknown) {
  if (!(reason instanceof ApiError)) return false;
  // Locally rejected requests include a connection or authority change.
  // Never use a new identity to check a write under the old one.
  if (!reason.responseReceived) return true;
  if (reason.message === "DRIVE_PUBLICATION_UNCONFIRMED") return false;
  return (
    (reason.status >= 400 && reason.status < 500 && reason.status !== 408) ||
    (reason.status === 503 && reason.retryAfter !== undefined)
  );
}

function driveUrl(node: string): string {
  return `/api/nodes/${encodeURIComponent(node)}/drive`;
}

function fileUrl(node: string, path: string, version: number): string {
  return `${driveUrl(node)}/file?${new URLSearchParams({ path, version: String(version) })}`;
}

function json(method: string, body: unknown): RequestInit {
  return {
    method,
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  };
}

export async function moveNodeDrive(source: string, destination: string) {
  await apiFetch(
    driveUrl(source),
    json("POST", { action: "move", destination, confirm: true }),
  );
}

export function NodeDrive({ node }: { node: string }) {
  const { t, locale } = useI18n();
  const [folder, setFolder] = useState("");
  const [version, setVersion] = useState<number>();
  const [after, setAfter] = useState<string>();
  const [uploading, setUploading] = useState(false);
  const [pending, setPending] = useState("");
  const [error, setError] = useState("");
  const [preview, setPreview] = useState<FilePreviewVersion>();
  const url = driveUrl(node);
  const client = useQueryClient();
  const drive = useQuery({
    queryKey: ["node-drive", node, folder, version, after],
    queryFn: () => {
      const query = new URLSearchParams();
      if (folder) query.set("prefix", folder);
      if (version !== undefined) query.set("version", String(version));
      if (after) query.set("after", after);
      return apiFetch<DriveView>(`${url}?${query}`);
    },
    retry: false,
    refetchInterval: version === undefined ? 15000 : false,
  });
  const data = drive.isError ? undefined : drive.data;
  const actualVersion = version ?? data?.drive.head;
  const number = new Intl.NumberFormat(locale);
  const record = (value: Publication | { updated: boolean }) => {
    if ("status" in value && value.status === "conflict")
      throw new Error(`${t("driveConflict")} ${value.paths.join(", ")}`);
  };
  async function act(job: () => Promise<void>) {
    setError("");
    setPending(t("driveBusy"));
    try {
      await job();
      await drive.refetch();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      setPending("");
    }
  }
  async function mutate(body: unknown) {
    record(
      await apiFetch<Publication | { updated: boolean }>(
        url,
        json("POST", body),
      ),
    );
  }
  // A lost commit reply does not tell us whether the file changed. Discard
  // the old listing, including any pinned version or cursor. Only a fresh
  // authorized read of the current folder can show what is there now.
  async function publishFile(path: string, body: FilePublication) {
    const generation = transportGeneration();
    const restoring = "action" in body;
    const endpoint = restoring ? url : `${url}/uploads`;
    let result: Publication;
    try {
      result = readPublication(
        await apiFetch<unknown>(endpoint, json("POST", body)),
      );
    } catch (reason) {
      if (generation !== transportGeneration() || refusedPublication(reason))
        throw reason;
      const message = t(
        restoring ? "driveRestoreUnconfirmed" : "driveUploadUnconfirmed",
      );
      setUploading(false);
      setPreview(undefined);
      const parent = path.split("/").slice(0, -1).join("/");
      client.removeQueries({
        queryKey: ["node-drive", node],
        predicate: ({ queryKey: [, , prefix, revision, cursor] }) =>
          prefix !== parent || revision !== undefined || cursor !== undefined,
      });
      void client.resetQueries({
        queryKey: ["node-drive", node, parent, undefined, undefined],
        exact: true,
      });
      setVersion(undefined);
      openFolder(parent);
      throw new Error(message);
    }
    record(result);
  }
  /** The base a write to `path` names: the head version when the path holds
   * a file at head, "new" when the server confirms it does not. The listing
   * shows one page of one folder, so it cannot tell. */
  async function baseFor(path: string, head: number): Promise<number | "new"> {
    try {
      const response = await authenticatedFetch(fileUrl(node, path, head), {
        headers: { Range: "bytes=0-0" },
      });
      await response.body?.cancel();
      return head;
    } catch (reason) {
      if (reason instanceof ApiError && reason.status === 404) return "new";
      // An empty file has no first byte to return.
      if (reason instanceof ApiError && reason.status === 416) return head;
      throw reason;
    }
  }
  async function restore(id: string, path: string) {
    if (!data) return;
    const base = await baseFor(path, data.drive.head);
    if (base !== "new" && !window.confirm(t("driveRestoreReplace"))) return;
    await publishFile(path, { action: "restore", id, base_version: base });
  }
  async function upload(file: File, destination: string, index: boolean) {
    if (!data) return;
    const path = destination.replace(/^\/+/, "");
    const base_version = await baseFor(path, data.drive.head);
    // Any size goes in resumable parts (tus 1.0); the Drive then publishes
    // the finished upload without copying it.
    const upload_id = await uploadFile(file, (sent, total) =>
      setPending(`${number.format(sent)} / ${number.format(total)} B`),
    );
    await publishFile(path, {
      upload_id,
      path,
      base_version,
      index,
    });
    setUploading(false);
  }
  async function download(file: DriveFile) {
    if (actualVersion === undefined) return;
    const href = fileUrl(node, file.path, actualVersion);
    // Browser navigation streams directly to the download target. OPFS isn't
    // required, so authenticated desktop downloads can use the fetch stream.
    if (!desktopAvailable() && !sessionStorage.getItem("aidash-context")) {
      window.location.assign(href);
      return;
    }
    const response = await authenticatedFetch(href);
    const name = file.path.split("/").at(-1) || "file";
    if ("showSaveFilePicker" in window && response.body) {
      const picker = window.showSaveFilePicker as (options: {
        suggestedName: string;
      }) => Promise<{ createWritable(): Promise<WritableStream<Uint8Array>> }>;
      const handle = await picker({ suggestedName: name });
      await response.body.pipeTo(await handle.createWritable());
      return;
    }
    const target = URL.createObjectURL(await response.blob());
    const link = document.createElement("a");
    link.href = target;
    link.download = name;
    link.click();
    window.setTimeout(() => URL.revokeObjectURL(target), 2000);
  }
  async function previewFile(file: DriveFile) {
    if (actualVersion === undefined || file.size > FILE_PREVIEW_BYTE_LIMIT)
      return;
    setPreview({
      bytes: await (
        await authenticatedFetch(fileUrl(node, file.path, actualVersion))
      ).arrayBuffer(),
      fileName: file.path,
      mediaType: file.media_type,
    });
  }
  function openFolder(next: string) {
    setFolder(next);
    setAfter(undefined);
  }
  // A file and a folder may share a name, so each kind has its own key.
  const rows = new Map<string, { name: string; file: DriveFile | null }>();
  for (const file of data?.files ?? []) {
    const relative = folder ? file.path.slice(folder.length + 1) : file.path;
    const separator = relative.indexOf("/");
    const name = separator === -1 ? relative : relative.slice(0, separator);
    const isFile = separator === -1;
    rows.set(`${isFile ? "file" : "folder"}:${name}`, {
      name,
      file: isFile ? file : null,
    });
  }
  return (
    <Panel title={t("driveTitle")}>
      {drive.isPending && <Loading />}
      {drive.isError && (
        <>
          <Alert>{drive.error.message}</Alert>
          <Button
            variant="outline"
            disabled={drive.isFetching || !!pending}
            onClick={() => void drive.refetch()}
          >
            {t("refresh")}
          </Button>
        </>
      )}
      {error && <Alert>{error}</Alert>}
      {data && (
        <div className="grid gap-4">
          <div className="flex flex-wrap items-center gap-2">
            <Button
              variant="outline"
              disabled={!folder}
              onClick={() =>
                openFolder(folder.split("/").slice(0, -1).join("/"))
              }
            >
              {t("driveParentFolder")}
            </Button>
            <span className="font-mono">/{folder}</span>
            <label className="ml-auto flex gap-2">
              {t("driveVersion")}
              <select
                value={version ?? ""}
                onChange={(event) => {
                  setVersion(
                    event.target.value ? Number(event.target.value) : undefined,
                  );
                  setAfter(undefined);
                }}
              >
                <option value="">{t("driveCurrent")}</option>
                {data.versions.map((item) => (
                  <option key={item.version} value={item.version}>
                    {item.version} · {item.author} ·{" "}
                    {new Date(item.created_at).toLocaleDateString(locale)}
                  </option>
                ))}
              </select>
            </label>
            {data.can_write && version === undefined && (
              <Button disabled={!!pending} onClick={() => setUploading(true)}>
                {t("driveUpload")}
              </Button>
            )}
            {data.can_administer && (
              <Button
                variant="outline"
                disabled={!!pending}
                onClick={() =>
                  void act(() =>
                    mutate({ action: "close", closed: !data.drive.closed }),
                  )
                }
              >
                {t(data.drive.closed ? "driveReopen" : "driveClose")}
              </Button>
            )}
          </div>
          <Hint>
            {t("driveStored")} {number.format(data.drive_bytes)} B
            {data.scratch_bytes != null
              ? ` · ${t("driveScratchStored")} ${number.format(data.scratch_bytes)} B / ${number.format(data.scratch_capacity_bytes ?? 0)} B`
              : data.scratch_capacity_bytes != null &&
                ` · ${t("driveScratchCapacity")} ${number.format(data.scratch_capacity_bytes)} B`}
          </Hint>
          {pending && <output>{pending}</output>}
          <RowList>
            {[...rows].map(([key, { name, file }]) => (
              <div key={key} className="flex flex-wrap items-center gap-2 py-2">
                {file ? (
                  <>
                    <span className="min-w-0 flex-1 break-all">{name}</span>
                    <span className="text-xs text-muted-foreground">
                      {number.format(file.size)} B
                    </span>
                    {data.index_states
                      ?.filter(
                        (state) =>
                          state.path === file.path && state.state !== "indexed",
                      )
                      .map((state) => (
                        <span
                          key={state.path}
                          role="status"
                          className="text-xs text-muted-foreground"
                          title={state.reason ?? undefined}
                        >
                          {state.state === "waiting"
                            ? t("driveIndexWaiting")
                            : t("driveIndexNotIndexed")}
                          {state.reason ? `: ${state.reason}` : ""}
                        </span>
                      ))}
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={
                        !!pending || file.size > FILE_PREVIEW_BYTE_LIMIT
                      }
                      onClick={() => void act(() => previewFile(file))}
                    >
                      {t("drivePreview")}
                    </Button>
                    <Button
                      variant="ghost"
                      size="sm"
                      disabled={!!pending}
                      onClick={() => void act(() => download(file))}
                    >
                      {t("driveDownload")}
                    </Button>
                    {data.can_write && version === undefined && (
                      <Button
                        variant="ghost"
                        size="sm"
                        disabled={!!pending}
                        onClick={() =>
                          void act(() =>
                            mutate({
                              action: "trash",
                              path: file.path,
                              base_version: data.drive.head,
                            }),
                          )
                        }
                      >
                        {t("driveTrash")}
                      </Button>
                    )}
                  </>
                ) : (
                  <Button
                    variant="ghost"
                    onClick={() =>
                      openFolder(folder ? `${folder}/${name}` : name)
                    }
                  >
                    {name}/
                  </Button>
                )}
              </div>
            ))}
          </RowList>
          {data.next_after && (
            <Button
              variant="outline"
              onClick={() => setAfter(data.next_after ?? undefined)}
            >
              {t("driveMore")}
            </Button>
          )}
          {data.trash.length > 0 && (
            <details>
              <summary>{t("driveTrash")}</summary>
              <RowList>
                {data.trash.map((entry) => (
                  <div key={entry.id} className="flex items-center gap-3 py-2">
                    <span className="min-w-0 flex-1 break-all">
                      {entry.path}
                    </span>
                    <time dateTime={entry.expires_at}>
                      {new Date(entry.expires_at).toLocaleDateString(locale)}
                    </time>
                    {data.can_write && (
                      <Button
                        variant="outline"
                        size="sm"
                        disabled={!!pending}
                        onClick={() =>
                          void act(() => restore(entry.id, entry.path))
                        }
                      >
                        {t("driveRestore")}
                      </Button>
                    )}
                  </div>
                ))}
              </RowList>
            </details>
          )}
          {data.index_progress?.map((progress) => (
            <div key={progress.version} role="status">
              {t("driveIndexPreparing")} {progress.version} ·{" "}
              {number.format(progress.prepared)} /{" "}
              {number.format(progress.total)} {t("driveIndexPrepared")}
            </div>
          ))}
          {data.index_retries?.map((request) => (
            <EmbeddingRetryNotice
              key={request.retry.attempt}
              retry={request.retry}
              scope={{ version: request.version, path: request.path }}
              busy={!!pending}
              decide={(choice) =>
                void act(async () => {
                  try {
                    const answer = driveAnswer(request, choice);
                    if (answer) await mutate(answer);
                  } catch (reason) {
                    await drive.refetch();
                    throw reason;
                  }
                })
              }
            />
          ))}
          {data.index_confirmations.map((request) => (
            <div key={request.id} className="flex items-center gap-2">
              <span>
                {t("driveIndexEstimate")} {request.version} · $
                {new Intl.NumberFormat(locale, {
                  style: "currency",
                  currency: "USD",
                }).format(request.estimated_micros / 1_000_000)}
              </span>
              <Button
                disabled={!!pending}
                onClick={() =>
                  void act(() =>
                    mutate({ action: "confirm_index", id: request.id }),
                  )
                }
              >
                {t("driveIndexConfirm")}
              </Button>
            </div>
          ))}
        </div>
      )}
      {uploading && (
        <Modal
          title={t("driveUpload")}
          close={() => {
            if (!pending) setUploading(false);
          }}
        >
          <form
            className="grid gap-3"
            onSubmit={(event) => {
              event.preventDefault();
              const form = new FormData(event.currentTarget);
              const file = form.get("file");
              const path = String(form.get("path") || "");
              if (file instanceof File)
                void act(() =>
                  upload(
                    file,
                    path || [folder, file.name].filter(Boolean).join("/"),
                    form.has("index"),
                  ),
                );
            }}
          >
            <Field label={t("driveFile")}>
              <Input type="file" name="file" required />
            </Field>
            <Field label={t("driveDestination")}>
              <Input name="path" placeholder={folder ? `${folder}/` : "/"} />
            </Field>
            <label className="flex gap-2">
              <input type="checkbox" name="index" defaultChecked />
              {t("driveIndex")}
            </label>
            {error && <Alert>{error}</Alert>}
            {pending && <output>{pending}</output>}
            <Button disabled={!!pending}>{t("driveUpload")}</Button>
          </form>
        </Modal>
      )}
      {preview && actualVersion !== undefined && (
        <Modal title={preview.fileName} close={() => setPreview(undefined)}>
          <FilePreviewRenderer
            {...preview}
            resolveRelativePath={async (reference) => {
              const path = resolveRelativeFilePath(preview.fileName, reference);
              const sibling = data?.files.find((file) => file.path === path);
              if (
                !sibling ||
                sibling.size > FILE_PREVIEW_BYTE_LIMIT ||
                !sibling.media_type.startsWith("image/")
              )
                return null;
              const response = await authenticatedFetch(
                fileUrl(node, sibling.path, actualVersion),
              );
              return {
                bytes: await response.arrayBuffer(),
                fileName: sibling.path,
                mediaType: sibling.media_type,
              };
            }}
          />
        </Modal>
      )}
    </Panel>
  );
}
