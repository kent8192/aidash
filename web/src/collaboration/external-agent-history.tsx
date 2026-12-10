import { useRef, useState } from "react";
import {
  useInfiniteQuery,
  useMutation,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import { Button } from "../components/ui/button";
import { Hint } from "../components/patterns";
import { taskCreate } from "../generated/aidash";
import type { Task } from "../types";
import { apiFetch } from "../transport";
import { JsonView, Panel, useI18n } from "../ui";

type Source = "client" | "live" | "replayed";
type Extraction = {
  run: string;
  thread: string;
  assignTask: (task: Task) => void;
};

type Exchange = {
  exchange_id: string;
  captured_at: string;
  started_at?: string;
  record_count: number;
  delegation_id?: string;
  previous_exchange_id?: string;
  harness?: string;
  status?: string;
  history_recovery?: string;
  history_truncated?: boolean;
  model?: string;
  adapter_version?: string;
  stop_reason?: string;
  first_response_ms?: number;
  turn_ms?: number;
  recovered?: boolean;
};

type HistoryPage = {
  exchanges: Exchange[];
  next_before: string | null;
};

type RecordEntry = {
  source: Source;
  sequence: number;
  observed_at_unix_ms: number | null;
  session_id: string;
  method: string;
  payload: Record<string, unknown>;
};

type Finding = {
  kind: "decision" | "source" | "open_question";
  text: string;
  records: number[];
};

type ExchangeDetail = {
  records: RecordEntry[];
  findings?: { items: Finding[] };
};

const copy = {
  "en-US": {
    title: "External Agent history",
    failure: "Could not load External Agent history.",
    loading: "Loading records…",
    noRecords: "No ACP events captured.",
    more: "Load earlier exchanges",
    count: (n: number) => (n === 1 ? "1 record" : `${n} records`),
    exchanges: (n: number) => `${n} exchanges`,
    continuation: "Follow-up",
    recovered: "Recovered history",
    partial: "Partial history",
    truncated: "Captured history is incomplete",
    unavailable: "History recovery unavailable",
    unknownHarness: "External Agent",
    metadata: {
      model: "Model",
      adapter: "Adapter version",
      stop: "Stop reason",
      first: "Time to first response",
      turn: "Turn duration",
    },
    status: {
      prepared: "Queued",
      submitted: "Submitted",
      running: "Running",
      cancelling: "Cancelling",
      authenticated: "Signed in",
      withdrawn: "Withdrawn",
      completed: "Completed",
      failed: "Failed",
      cancelled: "Cancelled",
      uncertain: "Outcome unknown",
      authentication_required: "Sign-in required",
      anthropic_api_key_required: "Anthropic API key required",
      anthropic_api_key_rejected: "Anthropic API key rejected",
      allowance_exhausted: "Allowance exhausted",
    },
    source: { client: "Aidash request", live: "Live", replayed: "Replayed" },
    findings: "Findings",
    extract: "Create findings task",
    extractionTitle: "Extract External Agent findings",
    extractionDescription:
      "Extract decisions, sources, and open questions from the selected External Agent exchange.",
    extractionCreated: "Findings task created.",
    assign: "Assign an Agent",
    noFindings: "No source-backed findings in this exchange.",
    finding: {
      decision: "Decision",
      source: "Source",
      open_question: "Open question",
    },
    record: (n: number) => `Record ${n}`,
  },
  "ja-JP": {
    title: "External Agent の履歴",
    failure: "External Agent の履歴を読み込めませんでした。",
    loading: "記録を読み込み中…",
    noRecords: "ACP イベントの記録はありません。",
    more: "以前の記録を読み込む",
    count: (n: number) => `${n} 件の記録`,
    exchanges: (n: number) => `${n} 件のやり取り`,
    continuation: "続きの依頼",
    recovered: "再取得した履歴",
    partial: "履歴の一部を再取得",
    truncated: "取得できた履歴は一部です",
    unavailable: "履歴を再取得できませんでした",
    unknownHarness: "External Agent",
    metadata: {
      model: "モデル",
      adapter: "アダプターバージョン",
      stop: "終了理由",
      first: "最初の応答まで",
      turn: "ターンの実行時間",
    },
    status: {
      prepared: "待機中",
      submitted: "送信済み",
      running: "実行中",
      cancelling: "キャンセル中",
      authenticated: "サインイン済み",
      withdrawn: "取り消し",
      completed: "完了",
      failed: "失敗",
      cancelled: "キャンセル",
      uncertain: "結果不明",
      authentication_required: "サインインが必要",
      anthropic_api_key_required: "Anthropic API キーが必要",
      anthropic_api_key_rejected: "Anthropic API キーが無効",
      allowance_exhausted: "利用枠切れ",
    },
    source: { client: "Aidash からの依頼", live: "ライブ", replayed: "再取得" },
    findings: "履歴から抽出した項目",
    extract: "抽出 Task を作成",
    extractionTitle: "External Agent の履歴を抽出",
    extractionDescription:
      "選択した External Agent のやり取りから、判断・出典・未解決事項を抽出してください。",
    extractionCreated: "抽出 Task を作成しました。",
    assign: "Agent を割り当て",
    noFindings: "このやり取りには出典を確認できる抽出項目がありませんでした。",
    finding: { decision: "判断", source: "出典", open_question: "未解決事項" },
    record: (n: number) => `記録 ${n}`,
  },
} as const;

const harnessLabels: Readonly<Record<string, string>> = {
  claude_code: "Claude Code",
  codex: "Codex",
  antigravity: "Antigravity",
};

export function ExternalAgentHistory({
  run,
  node,
  follow,
  extraction,
}: {
  run: string;
  node: string;
  follow: boolean;
  extraction?: Extraction;
}) {
  const { locale } = useI18n();
  const labels = copy[locale];
  const path = `/api/executions/${encodeURIComponent(run)}/external-agent-history`;
  const history = useInfiniteQuery({
    queryKey: ["external-agent-history", node, run],
    initialPageParam: null as string | null,
    queryFn: ({ pageParam, signal }) =>
      apiFetch<HistoryPage>(
        pageParam ? `${path}?before=${encodeURIComponent(pageParam)}` : path,
        { signal },
      ),
    getNextPageParam: (page) => page.next_before ?? undefined,
    refetchInterval: follow ? 5_000 : 15_000,
    retry: false,
  });
  if (history.isError) {
    return (
      <Panel title={labels.title}>
        <Hint>{labels.failure}</Hint>
      </Panel>
    );
  }
  const exchanges = history.data?.pages.flatMap((page) => page.exchanges) ?? [];
  if (exchanges.length === 0) return null;
  const delegations = new Map<string, Exchange[]>();
  for (const exchange of exchanges) {
    const id = exchange.delegation_id ?? exchange.exchange_id;
    const group = delegations.get(id);
    if (group) group.push(exchange);
    else delegations.set(id, [exchange]);
  }
  return (
    <Panel title={labels.title}>
      {Array.from(delegations, ([id, group]) => {
        const latest = group[0];
        if (group.length === 1) {
          return (
            <ExchangeHistory
              key={id}
              exchange={latest}
              path={path}
              node={node}
              follow={follow}
              extraction={extraction}
            />
          );
        }
        const harness =
          harnessLabels[latest.harness ?? ""] ?? labels.unknownHarness;
        const status = historyStatus(labels, latest.status);
        return (
          <details key={id} className="rounded-md border border-border">
            <summary className="cursor-pointer px-3 py-2 text-sm">
              {harness}
              <span className="ml-2 text-muted-foreground">
                {labels.exchanges(group.length)}
              </span>
              {status && (
                <span className="ml-2 text-muted-foreground">{status}</span>
              )}
            </summary>
            <div className="grid gap-2 border-t border-border p-3">
              {group.map((exchange) => (
                <ExchangeHistory
                  key={exchange.exchange_id}
                  exchange={exchange}
                  path={path}
                  node={node}
                  follow={follow}
                  extraction={extraction}
                  grouped
                />
              ))}
            </div>
          </details>
        );
      })}
      {history.hasNextPage && (
        <Button
          type="button"
          variant="outline"
          disabled={history.isFetchingNextPage}
          onClick={() => void history.fetchNextPage()}
        >
          {labels.more}
        </Button>
      )}
    </Panel>
  );
}

function historyStatus(
  labels: (typeof copy)[keyof typeof copy],
  status: string | undefined,
) {
  if (!status || !Object.hasOwn(labels.status, status)) return undefined;
  return labels.status[status as keyof typeof labels.status];
}

function ExchangeHistory({
  exchange,
  path,
  node,
  follow,
  extraction,
  grouped = false,
}: {
  exchange: Exchange;
  path: string;
  node: string;
  follow: boolean;
  extraction?: Extraction;
  grouped?: boolean;
}) {
  const { locale } = useI18n();
  const labels = copy[locale];
  const status = historyStatus(labels, exchange.status);
  const milliseconds = new Intl.NumberFormat(locale, {
    style: "unit",
    unit: "millisecond",
  });
  const metadata = [
    [labels.metadata.model, exchange.model],
    [labels.metadata.adapter, exchange.adapter_version],
    [labels.metadata.stop, exchange.stop_reason],
    [labels.metadata.first, exchange.first_response_ms],
    [labels.metadata.turn, exchange.turn_ms],
  ].filter(([, value]) => value !== undefined);
  const [open, setOpen] = useState(false);
  const url = `${path}/${encodeURIComponent(exchange.exchange_id)}`;
  const recordId = (sequence: number) =>
    `external-agent-${exchange.exchange_id}-${sequence}`;
  const report = useQuery({
    queryKey: ["external-agent-exchange", node, url],
    queryFn: ({ signal }) => apiFetch<ExchangeDetail>(url, { signal }),
    enabled: open && exchange.record_count > 0,
    // Findings can be saved while the Run is still live, so poll an open
    // exchange until they arrive whenever the Run is followed or finished.
    refetchInterval: (query) =>
      open && (follow || extraction) && !query.state.data?.findings
        ? 15_000
        : false,
    retry: false,
  });
  const date = exchange.started_at ?? exchange.captured_at;
  return (
    <details
      className="rounded-md border border-border"
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary className="cursor-pointer px-3 py-2 text-sm">
        {!grouped && exchange.harness && (
          <span className="mr-2">{harnessLabels[exchange.harness]}</span>
        )}
        <time dateTime={date}>{new Date(date).toLocaleString(locale)}</time>
        <span className="ml-2 text-muted-foreground">
          {labels.count(exchange.record_count)}
        </span>
        {exchange.recovered ? (
          <span className="ml-2 text-muted-foreground">
            {exchange.history_recovery === "partial"
              ? labels.partial
              : labels.recovered}
          </span>
        ) : (
          exchange.previous_exchange_id && (
            <span className="ml-2 text-muted-foreground">
              {labels.continuation}
            </span>
          )
        )}
        {status && <span className="ml-2 text-muted-foreground">{status}</span>}
        {exchange.history_truncated && (
          <span className="ml-2 text-muted-foreground">{labels.truncated}</span>
        )}
        {exchange.history_recovery === "unavailable" && (
          <span className="ml-2 text-muted-foreground">
            {labels.unavailable}
          </span>
        )}
      </summary>
      {open && (
        <div className="grid min-w-0 gap-2 border-t border-border p-3">
          {metadata.length > 0 && (
            <dl className="grid gap-x-3 gap-y-1 text-xs sm:grid-cols-2">
              {metadata.map(([label, value]) => (
                <div
                  key={label}
                  className="flex min-w-0 flex-wrap items-baseline gap-x-2"
                >
                  <dt className="text-muted-foreground">{label}</dt>
                  <dd className="break-all font-mono">
                    {typeof value === "number"
                      ? milliseconds.format(value)
                      : value}
                  </dd>
                </div>
              ))}
            </dl>
          )}
          {extraction && report.data && !report.data.findings && (
            <RequestFindings
              extraction={extraction}
              exchange={exchange.exchange_id}
            />
          )}
          {report.data?.findings?.items.length === 0 && (
            <Hint>{labels.noFindings}</Hint>
          )}
          {!!report.data?.findings?.items.length && (
            <section>
              <h4 className="mb-2 text-sm font-medium">{labels.findings}</h4>
              <ul className="grid gap-2 text-sm">
                {report.data.findings.items.map((finding, index) => (
                  <li key={index}>
                    <span className="mr-2 font-medium">
                      {labels.finding[finding.kind]}
                    </span>
                    {finding.text}
                    <span className="ml-2 inline-flex gap-2">
                      {finding.records.map((sequence) => (
                        <a
                          className="text-xs underline"
                          href={`#${recordId(sequence)}`}
                          key={sequence}
                          onClick={() => {
                            document
                              .getElementById(recordId(sequence))
                              ?.setAttribute("open", "");
                          }}
                        >
                          {labels.record(sequence)}
                        </a>
                      ))}
                    </span>
                  </li>
                ))}
              </ul>
            </section>
          )}
          {exchange.record_count === 0 ? (
            <Hint>{labels.noRecords}</Hint>
          ) : report.isError ? (
            <Hint>{labels.failure}</Hint>
          ) : report.isPending ? (
            <Hint>{labels.loading}</Hint>
          ) : (
            report.data?.records.map((record) => (
              <details
                id={recordId(record.sequence)}
                key={record.sequence}
                className="rounded border border-border"
              >
                <summary className="cursor-pointer px-2 py-1 text-xs">
                  <span className="font-mono">
                    {typeof record.payload.sessionUpdate === "string"
                      ? record.payload.sessionUpdate
                      : record.method}
                  </span>
                  <span className="ml-2 text-muted-foreground">
                    {labels.source[record.source]}
                  </span>
                  {record.observed_at_unix_ms !== null && (
                    <time className="ml-2 text-muted-foreground">
                      {new Date(record.observed_at_unix_ms).toLocaleTimeString(
                        locale,
                      )}
                    </time>
                  )}
                </summary>
                <div className="p-2">
                  <JsonView
                    value={{ ...record.payload, session_id: record.session_id }}
                  />
                </div>
              </details>
            ))
          )}
        </div>
      )}
    </details>
  );
}

function RequestFindings({
  extraction,
  exchange,
}: {
  extraction: Extraction;
  exchange: string;
}) {
  const { locale } = useI18n();
  const labels = copy[locale];
  const client = useQueryClient();
  const key = useRef<string | null>(null);
  const { run, thread, assignTask } = extraction;
  const request = useMutation({
    mutationFn: () => {
      key.current ??= crypto.randomUUID();
      return taskCreate(
        thread,
        {
          title: labels.extractionTitle,
          description: labels.extractionDescription,
          requirements: {
            extract_external_agent_findings: {
              run_id: run,
              exchange_id: exchange,
            },
          },
          parent_id: null,
        },
        { headers: { "Idempotency-Key": key.current } },
      );
    },
    onSuccess: () => client.invalidateQueries({ queryKey: ["thread", thread] }),
  });

  const task = request.data;
  return (
    <div className="flex flex-wrap items-center gap-2 text-sm">
      {task ? (
        <>
          <span role="status">{labels.extractionCreated}</span>
          <Button size="sm" variant="outline" onClick={() => assignTask(task)}>
            {labels.assign}
          </Button>
        </>
      ) : (
        <Button
          size="sm"
          variant="outline"
          disabled={request.isPending}
          onClick={() => request.mutate()}
        >
          {labels.extract}
        </Button>
      )}
      {request.error && <p role="alert">{request.error.message}</p>}
    </div>
  );
}
