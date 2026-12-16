import { Button } from "./components/ui/button";
import { useI18n } from "./ui";

export type EmbeddingRetry = {
  attempt: string;
  target: string;
  source: "drive" | "thread";
  ordinal: number;
  cost_micros: number | null;
};

export type RetryAnswer = {
  attempt: string;
  decision: "approve" | "decline";
};

export function EmbeddingRetryNotice({
  retry,
  scope,
  busy,
  decide,
}: {
  retry: EmbeddingRetry;
  scope: { version: number; path: string | null } | { revision: number };
  busy: boolean;
  decide: (answer: RetryAnswer) => void;
}) {
  const ja = useI18n().locale === "ja-JP";
  const personal = "version" in scope;
  const title = personal
    ? ja
      ? `Drive バージョン ${scope.version} の索引作成を保留中`
      : `Indexing paused for Drive version ${scope.version}`
    : ja
      ? `モデル切り替えを保留中（設定版 ${scope.revision}）`
      : `Model switch paused at revision ${scope.revision}`;
  const item =
    retry.source === "thread"
      ? ja
        ? "Thread の 1 項目"
        : "One Thread entry"
      : !personal
        ? ja
          ? "Drive の 1 項目"
          : "One Drive input"
        : ja
          ? `Drive の入力 ${retry.ordinal + 1}`
          : `Drive input ${retry.ordinal + 1}`;
  return (
    <section aria-label={title} className="grid gap-2 rounded-md border p-3">
      <strong>{title}</strong>
      <p className="break-all text-sm">
        <code>{retry.target}</code> ·{" "}
        {personal && scope.path && (
          <>
            <code>{scope.path}</code> ·{" "}
          </>
        )}
        {item} · {ja ? "試行" : "Attempt"} <code>{retry.attempt}</code>
      </p>
      <p>
        {ja
          ? "応答が確認できず、請求額は不明です。この 1 件を再送すると二重に課金される可能性があります。保存済みの結果は再利用します。"
          : "The reply is missing and the cost is unknown. Retrying this input may incur a second charge. Saved results will be reused."}
      </p>
      <p>
        {personal
          ? ja
            ? "辞退すると、この索引作成を終了します。ファイルと公開済みの索引は残ります。"
            : "Declining ends this request. Files and the published index stay available."
          : ja
            ? "回答までこの切り替えの Drive と Thread の有料処理を停止します。辞退すると切り替えを取り消し、現在のモデルを使い続けます。"
            : "Paid Drive and Thread work for this switch is paused. Declining cancels this switch and keeps the active model."}
      </p>
      <div className="flex flex-wrap gap-2">
        <Button
          disabled={busy}
          variant="outline"
          onClick={() =>
            decide({ attempt: retry.attempt, decision: "decline" })
          }
        >
          {personal
            ? ja
              ? "索引作成を終了"
              : "End indexing request"
            : ja
              ? "切り替えを取り消す"
              : "Cancel this switch"}
        </Button>
        <Button
          disabled={busy}
          onClick={() =>
            decide({ attempt: retry.attempt, decision: "approve" })
          }
        >
          {ja
            ? "再課金の可能性を了承して 1 回再送"
            : "Allow one retry with possible extra charge"}
        </Button>
      </div>
    </section>
  );
}
