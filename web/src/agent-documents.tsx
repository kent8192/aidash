import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { Alert, Disclosure, Group, Hint, Pre } from "./components/patterns";
import { useEffect, useRef, useState } from "react";
import { Field, useI18n } from "./ui";
import { uploadFile } from "./uploads";
import { apiFetch } from "./transport";
import type { ReferenceDocument } from "./generated/models";

// Reference Documents have no count, size, page or text caps (#1168): a set
// too large to send with every request is sent as a table of contents.
// Originals go to the server through resumable uploads (tus 1.0, ADR 0168)
// and are extracted there on the Runner, so the browser never reads them.
export type DocumentInput = ReferenceDocument & {
  data_base64?: string;
  /** A finished upload the server extracts when the agent is saved. */
  upload_id?: string;
};

const IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];

/** The type a document is recorded with; the server checks it by content. */
export function documentMediaType(file: File): string {
  if (IMAGE_TYPES.includes(file.type)) return file.type;
  if (/\.pdf$/i.test(file.name)) return "application/pdf";
  if (/\.docx$/i.test(file.name))
    return "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
  if (/\.pptx$/i.test(file.name))
    return "application/vnd.openxmlformats-officedocument.presentationml.presentation";
  if (/\.xlsx$/i.test(file.name))
    return "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
  if (/\.(txt|md|csv)$/i.test(file.name)) return "text/plain";
  throw new Error("documentUnsupported");
}

/** Upload one original; the server extracts it when the agent is saved. */
export async function uploadDocument(file: File): Promise<DocumentInput> {
  const media_type = documentMediaType(file);
  const upload_id = await uploadFile(file);
  return { name: file.name, media_type, text: "", upload_id };
}

/** A reference image for a workbench draft, kept whole as base64. */
export async function imageDocument(file: File): Promise<DocumentInput> {
  if (!IMAGE_TYPES.includes(file.type)) throw new Error("documentUnsupported");
  const bytes = new Uint8Array(await file.arrayBuffer());
  let binary = "";
  for (let i = 0; i < bytes.length; i += 8192)
    binary += String.fromCharCode(...bytes.subarray(i, i + 8192));
  return {
    name: file.name,
    media_type: file.type,
    text: "",
    data_base64: btoa(binary),
  };
}

export function AgentDocuments({
  documents,
  change,
  busyChange,
}: {
  documents: ReferenceDocument[];
  change: (documents: ReferenceDocument[]) => void;
  busyChange: (busy: boolean) => void;
}) {
  const { t } = useI18n();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const sequence = useRef(0);
  return (
    <Group legend={t("agentDocuments")}>
      <Hint>{t("agentDocumentsHelp")}</Hint>
      <Field label={t("documentUpload")}>
        <Input
          type="file"
          accept=".pdf,.docx,.pptx,.xlsx,.txt,.md,.csv,image/png,image/jpeg,image/gif,image/webp"
          multiple
          disabled={busy}
          onChange={async (event) => {
            const files = Array.from(event.target.files ?? []);
            event.target.value = "";
            const current = ++sequence.current;
            setBusy(true);
            busyChange(true);
            setError("");
            try {
              const next = [...documents];
              for (const file of files) next.push(await uploadDocument(file));
              if (current === sequence.current) change(next);
            } catch (error) {
              setError(
                t(
                  error instanceof Error && error.message.startsWith("document")
                    ? error.message
                    : "documentReadError",
                ),
              );
            } finally {
              setBusy(false);
              busyChange(false);
            }
          }}
        />
      </Field>
      {busy && <Hint role="status">{t("documentUploading")}</Hint>}
      {error && <Alert>{error}</Alert>}
      {documents.length > 0 && (
        <ul className="grid min-w-0 gap-2">
          {documents.map((document, index) => (
            <li
              key={`${index}-${document.name}`}
              className="flex min-w-0 items-start gap-2"
            >
              <Disclosure summary={document.name} className="min-w-0 flex-1">
                {document.media_type.startsWith("image/") ? (
                  <Hint>{document.media_type}</Hint>
                ) : (document as DocumentInput).upload_id ? (
                  <Hint>{t("documentUploaded")}</Hint>
                ) : (
                  <Pre>{document.text}</Pre>
                )}
              </Disclosure>
              <Button
                variant="ghost"
                size="sm"
                type="button"
                disabled={busy}
                onClick={() => change(documents.filter((_, i) => i !== index))}
              >
                {t("remove")} · {document.name}
              </Button>
            </li>
          ))}
        </ul>
      )}
    </Group>
  );
}

type DocumentState = {
  id: number;
  name: string;
  media_type: string;
  state: string;
  reason?: string | null;
  retry_at?: string | null;
  cancellable: boolean;
  retriable: boolean;
  pages?: number | null;
  pages_without_text: number[];
  skipped_pages: number[];
};
type DocumentStates = {
  documents: DocumentState[];
  extracting: number;
  cancelled: number;
};

/**
 * Follows the extraction of a new Agent version's uploaded Reference
 * Documents (#1168): the server extracts them after registration, and Runs of
 * the version start once none is still being extracted or cancelled. An
 * extraction that waits on the Runner shows why and when it is tried again;
 * the person who registered the agent may cancel it or try it now.
 */
export function DocumentExtraction({
  id,
  version,
  quiet = false,
}: {
  id: string;
  version: string;
  /**
   * Shown beside any agent: say nothing when the version has no uploaded
   * documents or the viewer did not register it (the server answers 404).
   */
  quiet?: boolean;
}) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const [status, setStatus] = useState<DocumentStates | null>(null);
  const [error, setError] = useState("");
  const [acting, setActing] = useState(false);
  // A new poll starts after each cancel or retry.
  const [round, setRound] = useState(0);
  const base = `/api/agents/personal/${encodeURIComponent(id)}/${encodeURIComponent(version)}/documents`;
  useEffect(() => {
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const poll = async () => {
      try {
        const next = await apiFetch<DocumentStates>(base);
        if (stopped) return;
        setStatus(next);
        setError("");
        if (next.extracting > 0) timer = setTimeout(poll, 3000);
      } catch (e) {
        if (stopped) return;
        if (quiet) return;
        setError(String(e));
        timer = setTimeout(poll, 10000);
      }
    };
    void poll();
    return () => {
      stopped = true;
      if (timer) clearTimeout(timer);
    };
  }, [base, round, quiet]);
  const act = async (document: DocumentState, action: "cancel" | "retry") => {
    setActing(true);
    try {
      setStatus(
        await apiFetch<DocumentStates>(`${base}/${document.id}/${action}`, {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: "{}",
        }),
      );
      setError("");
      setRound((value) => value + 1);
    } catch (e) {
      setError(String(e));
    } finally {
      setActing(false);
    }
  };
  if (!status) return error ? <Alert>{error}</Alert> : null;
  if (quiet && status.documents.length === 0) return null;
  const done = status.documents.length - status.extracting - status.cancelled;
  const at = (value: string) =>
    new Date(value).toLocaleString(locale, {
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    });
  const describe = (document: DocumentState) => {
    switch (document.state) {
      case "extracting":
        return document.retry_at
          ? `${ja ? "待機中" : "waiting"}${document.reason ? ` (${document.reason})` : ""} · ${ja ? "次の試行" : "next try"} ${at(document.retry_at)}`
          : ja
            ? "抽出中"
            : "extracting";
      case "cancelled":
        return `${ja ? "取り消しました" : "cancelled"}${document.reason ? ` (${document.reason})` : ""}`;
      case "failed":
        return `${ja ? "読み取れません" : "could not be read"}${document.reason ? ` (${document.reason})` : ""}`;
      default:
        return `${document.pages ? `${document.pages} ${ja ? "ページ" : "pages"}` : ja ? "完了" : "ready"}${
          document.skipped_pages.length
            ? ` · ${ja ? "飛ばしたページ" : "skipped pages"}: ${document.skipped_pages.join(", ")}`
            : ""
        }`;
    }
  };
  return (
    <Group legend={ja ? "資料の抽出" : "Document extraction"}>
      {error && <Alert>{error}</Alert>}
      <Hint role="status">
        {status.cancelled > 0
          ? ja
            ? `${status.cancelled} 件の抽出を取り消しました。再試行するまでこのエージェントは実行できません。`
            : `${status.cancelled} extractions are cancelled. The agent cannot run until they are retried.`
          : status.extracting > 0
            ? ja
              ? `${status.documents.length} 件中 ${done} 件を抽出しました。すべて終わるとこのエージェントを実行できます。`
              : `${done} of ${status.documents.length} documents extracted. The agent can run once all are done.`
            : ja
              ? "すべての資料の抽出が終わりました。"
              : "Every document is extracted."}
      </Hint>
      <ul className="grid min-w-0 gap-1">
        {status.documents.map((document) => (
          <li key={document.id} className="min-w-0 text-sm">
            {document.name}
            {" · "}
            {describe(document)}
            {document.cancellable && (
              <Button
                variant="ghost"
                size="sm"
                type="button"
                disabled={acting}
                onClick={() => void act(document, "cancel")}
              >
                {ja ? "取り消す" : "Cancel"}
              </Button>
            )}
            {document.retriable &&
              (document.state === "cancelled" || document.retry_at) && (
                <Button
                  variant="outline"
                  size="sm"
                  type="button"
                  disabled={acting}
                  onClick={() => void act(document, "retry")}
                >
                  {ja ? "今すぐ再試行" : "Retry now"}
                </Button>
              )}
          </li>
        ))}
      </ul>
    </Group>
  );
}
