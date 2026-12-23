import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Share2, Undo2 } from "lucide-react";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import { Textarea } from "./components/ui/textarea";
import { Badge as StatusBadge } from "./components/ui/badge";
import { Alert, Hint, Notice } from "./components/patterns";
import { Field, Modal, Panel, useI18n } from "./ui";
import { useNodes } from "./nodes";
import { apiFetch } from "./transport";
import {
  blockReasonLabel,
  defaultPromotionTarget,
  parseBlockedReasonsFromError,
  parseGrantList,
  parsePromotionPreview,
  type PromotionResult,
  type PromotionSource,
  type PromotionTarget,
  type UnshareResult,
} from "./memory-promotion-model";

function targetKey(target: PromotionTarget): string {
  return target.kind === "tenant" ? "tenant" : `node:${target.node ?? ""}`;
}

export function PromoteEpisodeButton({
  thread,
  source,
  defaultNode,
}: {
  thread: string;
  source: PromotionSource;
  defaultNode?: string;
}) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const text = (en: string, jp: string) => (ja ? jp : en);
  const [open, setOpen] = useState(false);

  return (
    <>
      <Button
        variant="outline"
        size="sm"
        type="button"
        onClick={() => setOpen(true)}
      >
        <Share2 aria-hidden />
        {text("Promote to Memory", "メモリに昇格")}
      </Button>
      {open && (
        <PromoteEpisodeModal
          thread={thread}
          source={source}
          defaultNode={defaultNode}
          close={() => setOpen(false)}
        />
      )}
    </>
  );
}

function PromoteEpisodeModal({
  thread,
  source,
  defaultNode,
  close,
}: {
  thread: string;
  source: PromotionSource;
  defaultNode?: string;
  close: () => void;
}) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const text = (en: string, jp: string) => (ja ? jp : en);
  const client = useQueryClient();
  const { nodes } = useNodes();
  const [target, setTarget] = useState<PromotionTarget>(() =>
    defaultPromotionTarget(defaultNode),
  );
  const [titleDraft, setTitleDraft] = useState<string | null>(null);
  const [markdownDraft, setMarkdownDraft] = useState<string | null>(null);
  const [topicDraft, setTopicDraft] = useState<string | null>(null);
  const [result, setResult] = useState<PromotionResult | null>(null);
  const [idempotencyKey] = useState(() => crypto.randomUUID());

  const previewQuery = useQuery({
    queryKey: ["memory-promotion-preview", thread, source, targetKey(target)],
    queryFn: async () =>
      parsePromotionPreview(
        await apiFetch<unknown>(
          `/api/threads/${thread}/memory/promotions/preview`,
          {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ source, target }),
          },
        ),
      ),
    retry: false,
  });

  const preview = previewQuery.data;
  const title = titleDraft ?? preview?.title ?? "";
  const markdown = markdownDraft ?? preview?.markdown ?? "";
  const topic = topicDraft ?? preview?.topic ?? "";
  const effectiveNode =
    target.kind === "node"
      ? (target.node ??
        preview?.target_node ??
        defaultNode ??
        nodes[0]?.name ??
        "")
      : "";

  const promoteMutation = useMutation({
    mutationFn: async () => {
      if (!preview) throw new Error("Promotion preview is unavailable");
      return apiFetch<PromotionResult>(
        `/api/threads/${thread}/memory/promotions`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            source,
            target,
            title,
            markdown,
            topic: topic.trim() || null,
            expected_source_revision: preview.source_revision,
            idempotency_key: idempotencyKey,
          }),
        },
      );
    },
    onSuccess: (created) => {
      setResult(created);
      void client.invalidateQueries({ queryKey: ["memory-grants"] });
    },
  });

  const blockedFromConfirm = parseBlockedReasonsFromError(
    promoteMutation.error,
  );
  const blockedReasons =
    preview?.promotable === false
      ? preview.blocked_reasons
      : blockedFromConfirm;
  const canConfirm =
    !!preview &&
    preview.promotable &&
    markdown.trim().length > 0 &&
    !promoteMutation.isPending &&
    !result;

  return (
    <Modal
      title={text("Promote Episode to Memory", "Episodeをメモリに昇格")}
      close={close}
    >
      <div className="grid gap-4">
        <Hint>
          {text(
            "Review and edit the Phase 1 Memory Episode before sharing it. Confirming creates an independent sharing grant that you can unshare anytime.",
            "共有する前にPhase 1のMemory Episodeを確認・編集してください。確定すると独立した共有Grantが作成され、いつでも共有解除できます。",
          )}
        </Hint>
        <div className="grid gap-3 sm:grid-cols-2">
          <Field label={text("Target scope", "昇格先スコープ")}>
            <NativeSelect
              value={target.kind}
              disabled={promoteMutation.isPending || !!result}
              onChange={(event) => {
                const kind = event.currentTarget.value;
                setResult(null);
                promoteMutation.reset();
                setTarget(
                  kind === "tenant"
                    ? { kind: "tenant" }
                    : defaultPromotionTarget(defaultNode ?? nodes[0]?.name),
                );
              }}
            >
              <option value="node">
                {text("Node (default)", "Node（既定）")}
              </option>
              <option value="tenant">{text("Tenant", "Tenant")}</option>
            </NativeSelect>
          </Field>
          {target.kind === "node" && (
            <Field label={text("Target Node", "対象Node")}>
              <NativeSelect
                value={effectiveNode}
                disabled={promoteMutation.isPending || !!result}
                onChange={(event) => {
                  setResult(null);
                  promoteMutation.reset();
                  setTarget({
                    kind: "node",
                    node: event.currentTarget.value || null,
                  });
                }}
              >
                {nodes.length === 0 && (
                  <option value={effectiveNode}>
                    {effectiveNode || text("Current Node", "現在のNode")}
                  </option>
                )}
                {nodes.map((node) => (
                  <option key={node.name} value={node.name}>
                    {node.label} ({node.name})
                  </option>
                ))}
              </NativeSelect>
            </Field>
          )}
        </div>

        {previewQuery.isPending && (
          <Hint role="status">
            {text("Loading Episode preview…", "Episodeプレビューを読み込み中…")}
          </Hint>
        )}
        {previewQuery.error && <Alert>{previewQuery.error.message}</Alert>}
        {blockedReasons.length > 0 && (
          <Alert>
            <div className="grid gap-1">
              <strong>
                {text(
                  "Direct Episode Promotion is blocked",
                  "直接のEpisode昇格はブロックされています",
                )}
              </strong>
              <ul className="list-disc pl-4">
                {blockedReasons.map((reason) => (
                  <li key={reason}>{blockReasonLabel(reason, locale)}</li>
                ))}
              </ul>
            </div>
          </Alert>
        )}
        {promoteMutation.error && blockedFromConfirm.length === 0 && (
          <Alert>{promoteMutation.error.message}</Alert>
        )}

        {preview && (
          <>
            <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
              <StatusBadge tone="neutral">
                {preview.phase1_ready
                  ? text("Phase 1 ready", "Phase 1済み")
                  : text("Candidate draft", "候補下書き")}
              </StatusBadge>
              <span className="font-mono">
                source {preview.source_id.slice(0, 8)} · r
                {preview.source_revision}
              </span>
            </div>
            <div className="grid gap-3 sm:grid-cols-2">
              <Field label={text("Title", "タイトル")}>
                <Input
                  value={title}
                  disabled={
                    !preview.promotable || promoteMutation.isPending || !!result
                  }
                  onChange={(event) => setTitleDraft(event.currentTarget.value)}
                />
              </Field>
              <Field label={text("Topic", "トピック")}>
                <Input
                  value={topic}
                  disabled={
                    !preview.promotable || promoteMutation.isPending || !!result
                  }
                  onChange={(event) => setTopicDraft(event.currentTarget.value)}
                />
              </Field>
            </div>
            <Field label={text("Episode Markdown", "Episode Markdown")}>
              <Textarea
                rows={10}
                className="font-mono text-xs"
                value={markdown}
                disabled={
                  !preview.promotable || promoteMutation.isPending || !!result
                }
                onChange={(event) =>
                  setMarkdownDraft(event.currentTarget.value)
                }
              />
            </Field>
          </>
        )}

        {result && (
          <Notice>
            {text(
              `Promoted with grant ${result.grant_id}.`,
              `Grant ${result.grant_id} で昇格しました。`,
            )}{" "}
            <span className="font-mono text-[11px]">
              ({result.target.kind}
              {result.target_node ? `:${result.target_node}` : ""})
            </span>
          </Notice>
        )}

        <div className="flex justify-end gap-2">
          <Button variant="ghost" type="button" onClick={close}>
            {result ? text("Close", "閉じる") : text("Cancel", "キャンセル")}
          </Button>
          {!result && (
            <Button
              type="button"
              disabled={!canConfirm}
              onClick={() => promoteMutation.mutate()}
            >
              {promoteMutation.isPending
                ? text("Promoting…", "昇格中…")
                : text("Confirm promotion", "昇格を確定")}
            </Button>
          )}
        </div>
      </div>
    </Modal>
  );
}

export function MemoryGrantsPanel({ thread }: { thread?: string }) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const text = (en: string, jp: string) => (ja ? jp : en);
  const client = useQueryClient();
  const [notice, setNotice] = useState<string>("");
  const queryKey = ["memory-grants", thread ?? "all"];
  const params = thread ? `?thread_id=${encodeURIComponent(thread)}` : "";
  const grantsQuery = useQuery({
    queryKey,
    queryFn: async () =>
      parseGrantList(await apiFetch<unknown>(`/api/memory/grants${params}`)),
    retry: false,
  });

  const unshareMutation = useMutation({
    mutationFn: async (grantId: string) =>
      apiFetch<UnshareResult>(
        `/api/memory/grants/${encodeURIComponent(grantId)}/unshare`,
        { method: "POST" },
      ),
    onSuccess: (res) => {
      setNotice(
        text(
          `Unshared grant ${res.grant_id} (rebuild: ${res.rebuild_status}, topics: ${res.rebuilt_topics}). Personal memory and sibling grants stay intact.`,
          `Grant ${res.grant_id} の共有を解除しました（再構築: ${res.rebuild_status}、トピック数: ${res.rebuilt_topics}）。個人メモリと他の独立Grantは保持されます。`,
        ),
      );
      void client.invalidateQueries({ queryKey: ["memory-grants"] });
    },
  });

  const grants = grantsQuery.data ?? [];
  return (
    <Panel
      title={text("Promoted Episode grants", "昇格済みEpisodeの共有Grant")}
    >
      <Hint>
        {text(
          "Unsharing revokes only that specific grant and rebuilds affected target-scope topics while leaving your Personal original and any independent sibling grants intact.",
          "共有解除は指定したGrantのみを取り消し、影響する対象スコープのトピックを再構築します。元の個人メモリや他の独立Grantには影響しません。",
        )}
      </Hint>
      {grantsQuery.error && <Alert>{grantsQuery.error.message}</Alert>}
      {unshareMutation.error && <Alert>{unshareMutation.error.message}</Alert>}
      {notice && <Notice role="status">{notice}</Notice>}
      {!grantsQuery.isPending && grants.length === 0 && !grantsQuery.error && (
        <Hint>
          {text("No active sharing grants.", "有効な共有Grantはありません。")}
        </Hint>
      )}
      {grants.length > 0 && (
        <ul className="divide-y divide-border border-y border-border">
          {grants.map((grant) => (
            <li
              key={grant.grant_id}
              className="flex flex-wrap items-center justify-between gap-3 py-2.5 text-xs"
            >
              <div className="grid min-w-0 gap-0.5">
                <div className="flex flex-wrap items-center gap-2">
                  <strong className="truncate text-foreground">
                    {grant.title ?? text("Promoted episode", "昇格済みEpisode")}
                  </strong>
                  <StatusBadge tone="neutral">
                    {grant.scope_kind === "tenant"
                      ? "Tenant"
                      : `Node: ${grant.node ?? ""}`}
                  </StatusBadge>
                </div>
                <span className="font-mono text-[11px] text-muted-foreground">
                  grant {grant.grant_id} · source {grant.source_id.slice(0, 8)}{" "}
                  r{grant.source_revision}
                </span>
              </div>
              <Button
                variant="outline"
                size="sm"
                type="button"
                disabled={unshareMutation.isPending}
                onClick={() => unshareMutation.mutate(grant.grant_id)}
              >
                <Undo2 aria-hidden />
                {text("Unshare", "共有解除")}
              </Button>
            </li>
          ))}
        </ul>
      )}
    </Panel>
  );
}
