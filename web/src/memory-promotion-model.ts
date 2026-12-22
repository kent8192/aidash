export type PromotionTarget =
  | { kind: "node"; node?: string | null }
  | { kind: "tenant" };

export type PromotionSource =
  | { kind: "run"; run_id: string }
  | { kind: "deliverable"; message_id: string };

export type PromotionBlockReason =
  | "not_completed"
  | "not_personal_owner"
  | "remote_grant_run"
  | "duty_thread"
  | "shared_or_multi_party_thread"
  | "derived_card_thread"
  | "cross_thread_read"
  | "drive_read_dependency"
  | "memory_document_restricted"
  | "memory_document_scope_exceeds_target"
  | "memory_document_source_unavailable"
  | "legacy_memory_read"
  | "semantic_read"
  | "remote_read_dependency"
  | "external_call_dependency"
  | "source_revoked_or_restricted"
  | "transitive_run_dependency";

export type PromotionPreview = {
  source: PromotionSource;
  source_id: string;
  source_revision: number;
  target: PromotionTarget;
  target_node: string | null;
  title: string;
  markdown: string;
  topic: string;
  phase1_ready: boolean;
  promotable: boolean;
  blocked_reasons: PromotionBlockReason[];
  blocked_messages: string[];
};

export type PromotionResult = {
  grant_id: string;
  source_id: string;
  source_revision: number;
  document_id: string | null;
  virtual_path: string;
  topic: string;
  target: PromotionTarget;
  target_node: string | null;
  granted_by: string;
  granted_at: string;
  reused: boolean;
  synthesized_topics: number;
  synthesis_status: string;
};

export type SharingGrantView = {
  grant_id: string;
  source_id: string;
  source_revision: number;
  source_kind: string | null;
  origin_run_id: string | null;
  thread_id: string | null;
  scope_kind: "node" | "tenant";
  node: string | null;
  document_id: string | null;
  title: string | null;
  granted_by: string;
  granted_at: string;
  revoked_at: string | null;
};

export type UnshareResult = {
  grant_id: string;
  source_id: string;
  source_revision: number;
  scope_kind: "node" | "tenant";
  node: string | null;
  revoked_at: string;
  rebuilt_topics: number;
  rebuild_status: string;
};

export const BLOCK_REASON_LABELS: Record<
  PromotionBlockReason,
  { en: string; ja: string }
> = {
  not_completed: {
    en: "Only completed personal Runs or Deliverables can be promoted.",
    ja: "完了した個人Runまたは成果物のみ昇格できます。",
  },
  not_personal_owner: {
    en: "Only your own personal Run or Deliverable can be promoted.",
    ja: "ご自身の個人Runまたは成果物のみ昇格できます。",
  },
  remote_grant_run: {
    en: "Runs started by a Remote Grant cannot be promoted directly.",
    ja: "Remote Grantで開始されたRunは直接昇格できません。",
  },
  duty_thread: {
    en: "Duty Runs cannot be promoted directly.",
    ja: "DutyのRunは直接昇格できません。",
  },
  shared_or_multi_party_thread: {
    en: "Shared or multi-party Threads cannot be promoted directly. Publish an independent human-authored note instead.",
    ja: "共有または複数参加者のThreadは直接昇格できません。別の独立した人手の公開を行ってください。",
  },
  derived_card_thread: {
    en: "Card-derived Threads cannot be promoted directly.",
    ja: "カード派生のThreadは直接昇格できません。",
  },
  cross_thread_read: {
    en: "This Run read data from another Thread and cannot be promoted directly. Publish an independent human-authored note instead.",
    ja: "このRunは別Threadのデータを参照したため直接昇格できません。別の独立した人手の公開を行ってください。",
  },
  drive_read_dependency: {
    en: "This Run read a restricted or unverified Drive dependency and cannot be promoted directly. Publish an independent human-authored note instead.",
    ja: "このRunは制限付きまたは未検証のDrive依存を参照したため直接昇格できません。別の独立した人手の公開を行ってください。",
  },
  memory_document_restricted: {
    en: "This Run read a third-party restricted memory source and cannot be promoted directly (no confirmation bypass). Publish an independent human-authored note instead.",
    ja: "このRunは第三者の制限付きメモリを参照したため直接昇格できません（確認による回避不可）。別の独立した人手の公開を行ってください。",
  },
  memory_document_scope_exceeds_target: {
    en: "This Run read memory from a scope that cannot be escalated to the selected target scope.",
    ja: "このRunが参照したメモリのスコープは選択した昇格先にエスカレーションできません。",
  },
  memory_document_source_unavailable: {
    en: "A memory source read by this Run is unavailable or revoked; direct promotion is blocked.",
    ja: "このRunが参照したメモリ出典が利用不可または取り消し済みのため直接昇格できません。",
  },
  legacy_memory_read: {
    en: "This Run read legacy memory units whose scope cannot be verified for promotion.",
    ja: "このRunは昇格時のスコープを検証できない旧メモリ単位を参照しました。",
  },
  semantic_read: {
    en: "This Run read semantic index entries whose scope cannot be verified for promotion.",
    ja: "このRunは昇格時のスコープを検証できないセマンティック索引を参照しました。",
  },
  remote_read_dependency: {
    en: "This Run read a cross-Tenant remote dependency and cannot be promoted directly.",
    ja: "このRunは別Tenantのリモート依存を参照したため直接昇格できません。",
  },
  external_call_dependency: {
    en: "This Run read external service or tool output and cannot be promoted directly. Publish an independent human-authored note instead.",
    ja: "このRunは外部サービス・ツールの出力を参照したため直接昇格できません。別の独立した人手の公開を行ってください。",
  },
  source_revoked_or_restricted: {
    en: "The underlying memory source is revoked or marked third-party restricted.",
    ja: "元のメモリ出典が取り消し済み、または第三者の制限付きです。",
  },
  transitive_run_dependency: {
    en: "An upstream producer Run read restricted or unverifiable dependencies.",
    ja: "上流の生成Runが制限付きまたは検証不能な依存を参照しました。",
  },
};

export function defaultPromotionTarget(node?: string | null): PromotionTarget {
  return { kind: "node", node: node || null };
}

export function canOfferPromotion(phase: string): boolean {
  return phase === "COMPLETED";
}

export function blockReasonLabel(
  reason: string,
  locale: "en-US" | "ja-JP",
): string {
  const entry = (
    BLOCK_REASON_LABELS as Record<
      string,
      { en: string; ja: string } | undefined
    >
  )[reason];
  if (!entry) return reason;
  return locale === "ja-JP" ? entry.ja : entry.en;
}

export function parseBlockedReasonsFromError(error: unknown): string[] {
  if (typeof error !== "object" || error === null) return [];
  if ("detail" in error && isRecord(error.detail)) {
    const raw = error.detail.blocked_reasons;
    if (Array.isArray(raw)) {
      const parsed = raw.filter(
        (item): item is string =>
          typeof item === "string" && item in BLOCK_REASON_LABELS,
      );
      if (parsed.length > 0) return parsed;
    }
  }
  const message =
    "message" in error && typeof error.message === "string"
      ? error.message
      : "";
  const prefix = "episode_promotion_blocked:";
  if (!message.includes(prefix)) return [];
  const slice = message.slice(message.indexOf(prefix) + prefix.length);
  return slice
    .split(/[,\s]+/)
    .map((part) => part.trim())
    .filter((part) => part.length > 0 && part in BLOCK_REASON_LABELS);
}

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function parsePromotionPreview(value: unknown): PromotionPreview {
  if (
    !isRecord(value) ||
    typeof value.source_id !== "string" ||
    typeof value.source_revision !== "number" ||
    typeof value.title !== "string" ||
    typeof value.markdown !== "string" ||
    typeof value.topic !== "string" ||
    typeof value.phase1_ready !== "boolean" ||
    typeof value.promotable !== "boolean" ||
    !Array.isArray(value.blocked_reasons) ||
    !Array.isArray(value.blocked_messages)
  ) {
    throw new Error("Invalid Episode Promotion preview response");
  }
  return value as unknown as PromotionPreview;
}

export function parseGrantList(value: unknown): SharingGrantView[] {
  if (!isRecord(value) || !Array.isArray(value.grants)) {
    throw new Error("Invalid memory sharing grants response");
  }
  return value.grants.filter(
    (item): item is SharingGrantView =>
      isRecord(item) &&
      typeof item.grant_id === "string" &&
      typeof item.source_id === "string" &&
      typeof item.source_revision === "number" &&
      (item.scope_kind === "node" || item.scope_kind === "tenant"),
  );
}
