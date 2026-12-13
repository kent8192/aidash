export type ContextRecoveryFailure =
  | "source_selection_unavailable"
  | "source_selection_forbidden"
  | "source_selection_unapproved"
  | "source_selection_calls_exhausted"
  | "context_unreducible"
  | "decider_unapproved"
  | "decider_calls_exhausted"
  | "decider_unavailable"
  | "summary_unavailable"
  | "summary_allowance_exhausted"
  | "summary_invalid"
  | "overflow_retries_exhausted"
  | "output_truncated"
  | "refused";

export type SummaryScope = "until_accepted" | "run";

export type SummaryExhaustion = {
  pause_id: string;
  scope: SummaryScope;
  used: number;
  limit: number;
  last_reduction_tokens?: number | null;
  needed_tokens: number;
};

export type ContextRecoveryStateLike = {
  context_reason?: string | null;
  summary_exhaustion?: SummaryExhaustion | null;
};

export type LocaleCode = "en-US" | "ja-JP";

/**
 * The typed context-recovery reason for a currently paused Run. A Run that is
 * no longer paused yields nothing so stale snapshots never display pause copy.
 */
export function contextPauseReason(
  state: ContextRecoveryStateLike | null | undefined,
  control: string,
): string | undefined {
  if (control !== "PAUSED" || !state?.context_reason) return undefined;
  return state.context_reason;
}

/**
 * Summary allowance exhaustion details, returned only while paused for
 * `summary_allowance_exhausted` with a valid `pause_id` and `scope`.
 */
export function exhaustedSummary(
  state: ContextRecoveryStateLike | null | undefined,
  control: string,
): SummaryExhaustion | undefined {
  if (
    control !== "PAUSED" ||
    state?.context_reason !== "summary_allowance_exhausted"
  ) {
    return undefined;
  }
  const detail = state.summary_exhaustion;
  if (
    !detail ||
    typeof detail.pause_id !== "string" ||
    detail.pause_id.length === 0 ||
    (detail.scope !== "until_accepted" && detail.scope !== "run")
  ) {
    return undefined;
  }
  return detail;
}

/**
 * Manual recompaction may be requested only for renewable default exhaustion
 * (`until_accepted`). Explicit lifetime limits (`run`) cannot be extended.
 */
export function canManuallyRecompact(
  exhaustion: SummaryExhaustion | undefined,
): exhaustion is SummaryExhaustion {
  return Boolean(
    exhaustion &&
      exhaustion.scope === "until_accepted" &&
      exhaustion.pause_id.length > 0,
  );
}

const CONTEXT_FAILURE_COPY: Record<string, readonly [string, string]> = {
  summary_unavailable: [
    "The context Summary Stage is unavailable or not approved for this Run. Recheck approval, authority, or provider availability, then use ordinary Resume.",
    "この Run のコンテキスト要約ステージが利用できないか未承認です。承認・権限・プロバイダーの状態を確認してから通常の再開を行ってください。",
  ],
  context_unreducible: [
    "Mandatory context cannot fit the model window. Reduce instructions, tools, or pinned context.",
    "必須コンテキストがモデルのコンテキスト長に収まりません。指示文・ツール・固定コンテキストを減らしてください。",
  ],
  summary_invalid: [
    "The context summary was invalid or did not reduce the context.",
    "コンテキスト要約が無効だったか、コンテキストを削減できませんでした。",
  ],
  decider_unapproved: [
    "The Decider is not approved for this Run.",
    "この Run で使用する Decider が承認されていません。",
  ],
  decider_calls_exhausted: [
    "The Decider call allowance is exhausted.",
    "Decider の呼び出し上限に達しました。",
  ],
  decider_unavailable: [
    "The Decider is unavailable.",
    "Decider を利用できません。",
  ],
  source_selection_unavailable: [
    "The source selection Decider is unavailable.",
    "ソース選択 Decider を利用できません。",
  ],
  source_selection_forbidden: [
    "Source candidate disclosure is forbidden.",
    "ソース候補の開示が許可されていません。",
  ],
  source_selection_unapproved: [
    "The exact source selection Decider is not approved.",
    "指定されたソース選択 Decider が承認されていません。",
  ],
  source_selection_calls_exhausted: [
    "The source selection Decider call allowance is exhausted.",
    "ソース選択 Decider の呼び出し上限に達しました。",
  ],
  overflow_retries_exhausted: [
    "The provider still reported a context overflow after bounded recovery.",
    "制限付き復旧の後もプロバイダーからコンテキスト超過が報告されました。",
  ],
  output_truncated: [
    "The provider truncated its output; no tool call from it was dispatched.",
    "プロバイダーの出力が途中で打ち切られたため、ツール呼び出しは実行されませんでした。",
  ],
  refused: [
    "The provider refused the request.",
    "プロバイダーがリクエストを拒否しました。",
  ],
};

/**
 * Localized diagnostic message for a context-recovery pause reason, clearly
 * distinguishing allowance exhaustion from missing approval, denied sources,
 * provider failures, and legacy `summary_unavailable`.
 */
export function contextFailureMessage(
  reason: string,
  scope: SummaryScope | undefined,
  locale: LocaleCode,
): string {
  const ja = locale === "ja-JP";
  if (reason === "summary_allowance_exhausted") {
    if (scope === "until_accepted") {
      return ja
        ? "次の通常推論が受理されるまでの要約回数を使い切りました。この Run の再開権限があれば、手動再圧縮で要約をもう1回だけ許可できます。通常の再開や一括再開では回数は増えません。"
        : "This Run has used all summary calls available until the next accepted inference. A person who can resume this Run can authorize one more call. Ordinary and bulk Resume leave the allowance unchanged.";
    }
    if (scope === "run") {
      return ja
        ? "この Run に設定された要約回数の上限に達しました。通算の上限は延長できません。"
        : "This Run has reached its explicit lifetime limit for summary calls. The limit cannot be extended.";
    }
    return ja
      ? "要約回数の上限に達しました。"
      : "This Run has reached its summary call limit.";
  }
  const known = CONTEXT_FAILURE_COPY[reason];
  if (known) return known[ja ? 1 : 0];
  return ja
    ? `コンテキスト復旧により一時停止しました (${reason})。`
    : `Paused by context recovery (${reason}).`;
}

export type SummaryExhaustionFact = readonly [
  label: string,
  value: string,
  mono: boolean,
];

/**
 * Structured facts for `SummaryExhaustion`: scope, usage, limit, last summary
 * savings, and required token reduction.
 */
export function formatSummaryExhaustionFacts(
  exhaustion: SummaryExhaustion,
  locale: LocaleCode,
): SummaryExhaustionFact[] {
  const ja = locale === "ja-JP";
  const scopeLabel =
    exhaustion.scope === "until_accepted"
      ? ja
        ? "次の通常推論が受理されるまで（既定）"
        : "Until next accepted inference (default)"
      : ja
        ? "Run 通算（明示設定）"
        : "Run lifetime (explicit)";
  const savings = exhaustion.last_reduction_tokens;
  const hasSavings = savings != null;
  const savingsValue = hasSavings
    ? ja
      ? `${savings.toLocaleString(locale)} トークン`
      : `${savings.toLocaleString(locale)} tokens`
    : ja
      ? "記録なし"
      : "No previous summary";
  const neededValue = ja
    ? `${exhaustion.needed_tokens.toLocaleString(locale)} トークン`
    : `${exhaustion.needed_tokens.toLocaleString(locale)} tokens`;
  return [
    [ja ? "適用範囲" : "Scope", scopeLabel, false],
    [
      ja ? "要約の使用回数" : "Summary calls used",
      exhaustion.used.toLocaleString(locale),
      true,
    ],
    [
      ja ? "要約の上限回数" : "Summary call limit",
      exhaustion.limit.toLocaleString(locale),
      true,
    ],
    [ja ? "前回要約の削減量" : "Last summary saved", savingsValue, hasSavings],
    [ja ? "追加で必要な削減量" : "Required reduction", neededValue, true],
  ];
}
