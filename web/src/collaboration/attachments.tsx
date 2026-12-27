import { Button } from "../components/ui/button";
import { useEffect, useState } from "react";
import { Alert, Loading } from "../components/patterns";
import { useInfiniteQuery, useQueryClient } from "@tanstack/react-query";
import { Download, Eye, FileText } from "lucide-react";
import {
  channelAttachmentDescription,
  channelMessageHistory,
  getChannelAttachmentDownloadUrl,
} from "../generated/aidash";
import type { ChannelAttachment } from "../generated/models";
import { authenticatedFetch } from "../transport";
import { Modal, useI18n } from "../ui";
import { collaborationCopy } from "./copy";
import {
  attachmentWarningText,
  descriptionTooLong,
  mergeMessagePages,
} from "./conversation-model";
import { threadCopy } from "./thread-copy";

function AttachmentPreview({
  thread,
  attachment,
  close,
}: {
  thread: string;
  attachment: ChannelAttachment;
  close: () => void;
}) {
  const { locale } = useI18n();
  const [content, setContent] = useState<{
    image?: string;
    text?: string;
    error?: string;
  }>({});
  useEffect(() => {
    const controller = new AbortController();
    let objectUrl: string | undefined;
    void (async () => {
      try {
        const response = await authenticatedFetch(
          getChannelAttachmentDownloadUrl(thread, attachment.id),
          { signal: controller.signal },
        );
        const blob = await response.blob();
        if (controller.signal.aborted) return;
        if (/^image\/(png|jpeg|gif|webp)$/.test(attachment.media_type)) {
          objectUrl = URL.createObjectURL(blob);
          setContent({ image: objectUrl });
        } else {
          const text = await blob.text();
          if (!controller.signal.aborted) setContent({ text });
        }
      } catch (reason) {
        if (!controller.signal.aborted)
          setContent({
            error: reason instanceof Error ? reason.message : String(reason),
          });
      }
    })();
    return () => {
      controller.abort();
      if (objectUrl) URL.revokeObjectURL(objectUrl);
    };
  }, [thread, attachment.id, attachment.media_type]);
  return (
    <Modal title={attachment.filename} close={close}>
      {content.error ? (
        <Alert>{content.error}</Alert>
      ) : content.image ? (
        <img
          className="max-h-[70vh] w-full rounded-md border border-border object-contain"
          src={content.image}
          alt={attachment.filename}
        />
      ) : content.text !== undefined ? (
        <pre className="max-h-[70vh] overflow-auto whitespace-pre-wrap rounded-md border border-border bg-background p-3 font-mono text-xs leading-relaxed text-foreground">
          {content.text}
        </pre>
      ) : (
        <Loading>{collaborationCopy[locale].processing}</Loading>
      )}
    </Modal>
  );
}

export function AttachmentCard({
  thread,
  attachment,
}: {
  thread: string;
  attachment: ChannelAttachment;
}) {
  const { locale } = useI18n();
  const copy = collaborationCopy[locale];
  const [downloading, setDownloading] = useState(false),
    [preview, setPreview] = useState(false),
    [error, setError] = useState("");
  const previewable =
    /^image\/(png|jpeg|gif|webp)$/.test(attachment.media_type) ||
    /^text\//.test(attachment.media_type) ||
    attachment.media_type === "application/json";
  async function download() {
    setDownloading(true);
    setError("");
    try {
      const response = await authenticatedFetch(
        getChannelAttachmentDownloadUrl(thread, attachment.id),
      );
      const url = URL.createObjectURL(await response.blob());
      const link = document.createElement("a");
      link.href = url;
      link.download = attachment.filename;
      document.body.append(link);
      link.click();
      link.remove();
      window.setTimeout(() => URL.revokeObjectURL(url), 60_000);
    } catch (reason) {
      setError(
        `${copy.downloadFailed} ${reason instanceof Error ? reason.message : String(reason)}`,
      );
    } finally {
      setDownloading(false);
    }
  }
  return (
    <>
      <div className="inline-flex max-w-full items-stretch overflow-hidden rounded-md border border-border bg-surface text-xs">
        <button
          type="button"
          className="flex min-w-0 items-center gap-2 px-2 py-1 text-left transition-colors hover:bg-accent disabled:opacity-50"
          aria-label={`${copy.downloadAttachment}: ${attachment.filename}`}
          disabled={downloading}
          onClick={() => void download()}
        >
          <FileText aria-hidden className="size-3.5 shrink-0 text-faint" />
          <span className="truncate font-mono text-foreground">
            {attachment.filename}
          </span>
          <span className="shrink-0 font-mono tabular text-faint">
            {Math.max(1, Math.ceil(attachment.size_bytes / 1024))} KB
          </span>
          <Download aria-hidden className="size-3 shrink-0 text-faint" />
        </button>
        {previewable && (
          <button
            type="button"
            className="grid w-7 place-items-center border-l border-border text-faint transition-colors hover:bg-accent hover:text-foreground"
            aria-label={`${locale === "ja-JP" ? "プレビュー" : "Preview"}: ${attachment.filename}`}
            onClick={() => setPreview(true)}
          >
            <Eye aria-hidden className="size-3.5" />
          </button>
        )}
      </div>
      {attachment.no_assigned_agent_can_read && (
        <p className="mt-1 text-xs text-warning">
          {attachmentWarningText(attachment.media_type, threadCopy[locale])}
        </p>
      )}
      {attachment.media_type.startsWith("image/") && (
        <ImageDescription thread={thread} attachment={attachment} />
      )}
      {error && <Alert className="mt-1">{error}</Alert>}
      {preview && (
        <AttachmentPreview
          thread={thread}
          attachment={attachment}
          close={() => setPreview(false)}
        />
      )}
    </>
  );
}

/** An image's Image Description and index state; only its writer can save. */
function ImageDescription({
  thread,
  attachment,
}: {
  thread: string;
  attachment: ChannelAttachment;
}) {
  const { locale } = useI18n();
  const words = threadCopy[locale];
  const client = useQueryClient();
  const [editing, setEditing] = useState(false),
    [text, setText] = useState(attachment.description ?? ""),
    [saving, setSaving] = useState(false),
    [error, setError] = useState("");
  const state = attachment.index_state as
    | keyof typeof words.indexState
    | null
    | undefined;
  const tooLong = descriptionTooLong(text);
  async function save() {
    if (!text.trim() || tooLong) return;
    setSaving(true);
    setError("");
    try {
      await channelAttachmentDescription(thread, attachment.id, {
        description: text.trim(),
      });
      setEditing(false);
      await client.invalidateQueries({
        queryKey: ["channel-history", thread],
      });
    } catch (reason) {
      setError(
        `${words.imageDescriptionFailed} ${reason instanceof Error ? reason.message : String(reason)}`,
      );
    } finally {
      setSaving(false);
    }
  }
  return (
    <div className="mt-1 grid max-w-md gap-1 text-xs">
      {editing ? (
        <form
          className="flex items-center gap-1"
          onSubmit={(event) => {
            event.preventDefault();
            void save();
          }}
        >
          <input
            className="h-6 min-w-0 flex-1 rounded-sm border border-border bg-background px-2"
            aria-invalid={tooLong}
            value={text}
            disabled={saving}
            aria-label={`${words.imageDescription}: ${attachment.filename}`}
            onChange={(event) => setText(event.target.value)}
          />
          <Button
            size="sm"
            variant="outline"
            type="submit"
            disabled={saving || tooLong}
          >
            {words.saveImageDescription}
          </Button>
        </form>
      ) : (
        <p className="flex items-start gap-2 text-muted-foreground">
          {attachment.description && <span>{attachment.description}</span>}
          <button
            type="button"
            className="shrink-0 text-faint underline-offset-2 hover:text-foreground hover:underline"
            onClick={() => setEditing(true)}
          >
            {words.editImageDescription}
          </button>
        </p>
      )}
      {state && words.indexState[state] && (
        <span className="text-faint" data-index-state={state}>
          {words.indexState[state]}
        </span>
      )}
      {editing && tooLong && (
        <p className="text-destructive" role="alert">
          {words.imageDescriptionTooLong}
        </p>
      )}
      {error && <Alert>{error}</Alert>}
    </div>
  );
}

export function ChannelFiles({
  thread,
  focus,
}: {
  thread: string;
  focus?: string;
}) {
  const { locale } = useI18n();
  const copy = collaborationCopy[locale];
  const title =
    locale === "ja-JP" ? "チャンネルの共有ファイル" : "Shared channel files";
  const query = useInfiniteQuery({
    queryKey: ["channel-history", thread, null],
    initialPageParam: undefined as string | undefined,
    queryFn: ({ pageParam, signal }) =>
      channelMessageHistory(
        thread,
        { before: pageParam, limit: 40 },
        { signal },
      ),
    getNextPageParam: (page) => page.next_before ?? undefined,
    refetchInterval: 2000,
    retry: false,
  });
  const files = query.isError
    ? []
    : mergeMessagePages(query.data?.pages ?? []).flatMap(
        (entry) => entry.attachments,
      );
  return (
    <section className="grid gap-2" aria-label={title}>
      <h3 className="text-[11px] font-medium text-faint">{title}</h3>
      {focus && (
        <p
          className="rounded-md border border-border bg-muted px-2.5 py-1.5 font-mono text-xs text-foreground"
          data-focused-drive-version={focus}
          role="status"
        >
          {locale === "ja-JP"
            ? `対象バージョン: ${focus}`
            : `Selected version: ${focus}`}
        </p>
      )}
      {query.isError ? (
        <Alert>{copy.unavailable}</Alert>
      ) : (
        <>
          <p className="text-xs text-muted-foreground">
            {locale === "ja-JP"
              ? "読み込んだチャンネル履歴の添付ファイルです。"
              : "Attachments in loaded channel history."}
          </p>
          <ul className="grid gap-1.5">
            {files.map((file) => {
              const selected = focus === file.id;
              return (
                <li
                  key={file.id}
                  aria-current={selected ? "true" : undefined}
                  className={
                    selected
                      ? "min-w-0 rounded-md ring-2 ring-ring"
                      : "min-w-0"
                  }
                >
                  <AttachmentCard thread={thread} attachment={file} />
                </li>
              );
            })}
          </ul>
          {!query.isPending && files.length === 0 && (
            <p className="text-xs text-faint">{copy.empty}</p>
          )}
          {query.hasNextPage && (
            <Button
              variant="outline"
              size="sm"
              className="justify-self-start"
              type="button"
              disabled={query.isFetchingNextPage}
              onClick={() => void query.fetchNextPage()}
            >
              {collaborationCopy[locale].older}
            </Button>
          )}
        </>
      )}
    </section>
  );
}
