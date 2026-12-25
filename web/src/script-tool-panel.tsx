import {
  useCallback,
  useEffect,
  useRef,
  useState,
  type FormEvent,
} from "react";
import { Badge, type BadgeProps } from "./components/ui/badge";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { Textarea } from "./components/ui/textarea";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "./components/ui/table";
import { Alert, Hint, Loading } from "./components/patterns";
import {
  followInvocation,
  InvocationGone,
  type InvocationStatus,
} from "./script-invocation";
import { DataFlows } from "./data-flows";
import { apiFetch, ApiError } from "./transport";
import { useI18n } from "./ui";

export interface ScriptToolDependencyItem {
  ecosystem: string;
  lock_digest: string;
  digest: string;
  created_at: string;
}

export interface ScriptToolEffectsResponse {
  id: string;
  version: string;
  language: "python" | "shell" | "typescript";
  replay: "read_only" | "idempotent" | "unsafe";
  declared_effects: string[];
  pure: boolean;
  bundled_app: { id: string; version: string } | null;
  image: string | null;
  input_schema: Record<string, unknown>;
  output_schema: Record<string, unknown>;
  dependencies: ScriptToolDependencyItem[];
}

export interface ScriptToolTestReceiptItem {
  name: string;
  passed: boolean;
  output_digest: string | null;
  error: string | null;
  image_digest: string;
  ran_at: string;
}

export interface ScriptToolTestsResponse {
  id: string;
  version: string;
  all_passed: boolean;
  tests: ScriptToolTestReceiptItem[];
}

export interface ScriptToolInvocationItem {
  id: string;
  node: string;
  caller_kind: string;
  image_digest: string | null;
  output: unknown;
  idempotency_key: string | null;
  replay: "read_only" | "idempotent" | "unsafe";
  status: InvocationStatus;
  error: string | null;
  logs: Array<{
    ts?: string;
    level?: string;
    message?: string;
    fields?: Record<string, unknown>;
  }>;
  started_at: string;
  ended_at: string | null;
}

export interface ScriptToolInvocationsResponse {
  id: string;
  version: string;
  invocations: ScriptToolInvocationItem[];
}

export interface TryScriptToolResponse {
  invocation_id: string;
  status: InvocationStatus;
  deduplicated: boolean;
  tool: { id: string; version: string };
  agent: { id: string; version: string };
  task_id: string | null;
  thread_id: string | null;
  replay: "read_only" | "idempotent" | "unsafe";
  image_digest: string | null;
  output: unknown;
  error: string | null;
  logs: unknown[];
}

export interface ScriptToolPanelProps {
  toolId: string;
  version: string;
  defaultNode?: string;
}

function effectTone(effect: string): BadgeProps["tone"] {
  if (effect.startsWith("external:")) return "danger";
  if (
    effect === "notify" ||
    effect === "events:emit" ||
    effect.startsWith("agent:")
  )
    return "warning";
  if (effect.startsWith("records:") || effect.startsWith("model:"))
    return "brand";
  return "neutral";
}

function invocationTone(
  status: ScriptToolInvocationItem["status"],
): BadgeProps["tone"] {
  switch (status) {
    case "succeeded":
      return "success";
    case "refused":
    case "failed":
    case "cancelled":
      return "danger";
    case "uncertain":
      return "warning";
    case "running":
      return "brand";
  }
}

function errorText(err: unknown): string {
  if (err instanceof ApiError) return err.message;
  if (err instanceof Error) return err.message;
  return String(err);
}

/**
 * Registry detail panel for a Script tool version (#1657 d29).
 * Displays Declared Effects, deterministic example test results, invocation
 * audit history (including image digests), and a direct "try it" JSON runner.
 */
export function ScriptToolPanel({
  toolId,
  version,
  defaultNode = "",
}: ScriptToolPanelProps) {
  const { locale } = useI18n();
  const isJa = locale === "ja-JP";

  const basePath = `/api/registry/${encodeURIComponent(toolId)}/${encodeURIComponent(version)}/script`;

  const [effects, setEffects] = useState<ScriptToolEffectsResponse | null>(
    null,
  );
  const [tests, setTests] = useState<ScriptToolTestsResponse | null>(null);
  const [invocations, setInvocations] = useState<ScriptToolInvocationItem[]>(
    [],
  );
  const [loading, setLoading] = useState(true);
  const [loadError, setLoadError] = useState<string | null>(null);

  const [node, setNode] = useState<string | null>(null);
  const effectiveNode = node ?? defaultNode;
  const [idempotencyKey, setIdempotencyKey] = useState("");
  const [jsonInput, setJsonInput] = useState("{}");
  const [running, setRunning] = useState(false);
  const [runError, setRunError] = useState<string | null>(null);
  const [runResult, setRunResult] = useState<TryScriptToolResponse | null>(
    null,
  );
  const [expandedLogsId, setExpandedLogsId] = useState<string | null>(null);
  // The try whose end this panel waits for. A newer try or a closed panel ends the wait.
  const followed = useRef<object | null>(null);
  useEffect(
    () => () => {
      followed.current = null;
    },
    [basePath],
  );

  const loadAll = useCallback(async () => {
    setLoading(true);
    setLoadError(null);
    try {
      const [effectsRes, testsRes, invocationsRes] = await Promise.all([
        apiFetch<ScriptToolEffectsResponse>(`${basePath}/effects`),
        apiFetch<ScriptToolTestsResponse>(`${basePath}/tests`),
        apiFetch<ScriptToolInvocationsResponse>(
          `${basePath}/invocations?limit=50&offset=0`,
        ),
      ]);
      setEffects(effectsRes);
      setTests(testsRes);
      setInvocations(invocationsRes.invocations);
    } catch (err) {
      setLoadError(errorText(err));
    } finally {
      setLoading(false);
    }
  }, [basePath]);

  useEffect(() => {
    let active = true;
    Promise.all([
      apiFetch<ScriptToolEffectsResponse>(`${basePath}/effects`),
      apiFetch<ScriptToolTestsResponse>(`${basePath}/tests`),
      apiFetch<ScriptToolInvocationsResponse>(
        `${basePath}/invocations?limit=50&offset=0`,
      ),
    ])
      .then(([effectsRes, testsRes, invocationsRes]) => {
        if (!active) return;
        setEffects(effectsRes);
        setTests(testsRes);
        setInvocations(invocationsRes.invocations);
        setLoadError(null);
      })
      .catch((err) => {
        if (!active) return;
        setLoadError(errorText(err));
      })
      .finally(() => {
        if (!active) return;
        setLoading(false);
      });
    return () => {
      active = false;
    };
  }, [basePath]);

  const refreshInvocations = useCallback(async () => {
    const res = await apiFetch<ScriptToolInvocationsResponse>(
      `${basePath}/invocations?limit=50&offset=0`,
    );
    setInvocations(res.invocations);
  }, [basePath]);

  // The try's own result stands whether or not the list can be read again.
  const showHistory = async (turn: object) => {
    try {
      const res = await apiFetch<ScriptToolInvocationsResponse>(
        `${basePath}/invocations?limit=50&offset=0`,
      );
      if (followed.current === turn) setInvocations(res.invocations);
    } catch (err) {
      console.warn("The invocation history was not refreshed.", err);
    }
  };

  const handleTrySubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setRunError(null);
    setRunResult(null);

    const trimmedNode = effectiveNode.trim();
    if (!trimmedNode) {
      setRunError(
        isJa ? "Node 名を指定してください。" : "Please enter a Node name.",
      );
      return;
    }

    let parsedInput: unknown;
    try {
      parsedInput = JSON.parse(jsonInput);
    } catch (err) {
      setRunError(
        isJa
          ? `入力 JSON が不正です: ${errorText(err)}`
          : `Invalid JSON input: ${errorText(err)}`,
      );
      return;
    }

    const turn = {};
    followed.current = turn;
    setRunning(true);
    try {
      const payload: {
        node: string;
        input: unknown;
        idempotency_key?: string;
      } = {
        node: trimmedNode,
        input: parsedInput,
      };
      const trimmedKey = idempotencyKey.trim();
      if (trimmedKey) {
        payload.idempotency_key = trimmedKey;
      }
      const response = await apiFetch<TryScriptToolResponse>(
        `${basePath}/try`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(payload),
        },
      );
      if (followed.current !== turn) return;
      setRunResult(response);
      void showHistory(turn);
      // A repeated key can answer with a call that ended long ago.
      if (response.status !== "running") return;
      const ended = await followInvocation({
        load: async () =>
          (
            await apiFetch<ScriptToolInvocationsResponse>(
              `${basePath}/invocations?invocation=${encodeURIComponent(response.invocation_id)}`,
            )
          ).invocations[0],
        active: () => followed.current === turn,
        wait: () => new Promise((resolve) => setTimeout(resolve, 1000)),
      });
      if (!ended) return;
      setRunResult({
        ...response,
        status: ended.status,
        image_digest: ended.image_digest,
        output: ended.output,
        error: ended.error,
        logs: ended.logs,
      });
      void showHistory(turn);
    } catch (err) {
      if (followed.current !== turn) return;
      if (err instanceof InvocationGone) {
        setRunResult(null);
        setRunError(
          isJa
            ? "この呼び出しは読めなくなりました。削除されたか、閲覧できる権限がなくなっています。"
            : "This invocation can no longer be read. It was removed, or you may no longer see it.",
        );
        void showHistory(turn);
      } else setRunError(errorText(err));
    } finally {
      if (followed.current === turn) setRunning(false);
    }
  };

  if (loading) {
    return (
      <Loading>
        {isJa
          ? "Script tool の詳細を読み込み中…"
          : "Loading Script tool details…"}
      </Loading>
    );
  }

  if (loadError) {
    return <Alert retry={() => void loadAll()}>{loadError}</Alert>;
  }

  return (
    <section className="grid min-w-0 gap-6">
      <div className="grid gap-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-sm font-medium text-foreground">
            {isJa ? "Declared Effects" : "Declared Effects"}
          </h3>
          {effects && (
            <div className="flex flex-wrap items-center gap-2 text-xs text-muted-foreground">
              <Badge variant="outline">{effects.language}</Badge>
              <Badge variant="outline">replay: {effects.replay}</Badge>
              {effects.bundled_app && (
                <Badge variant="secondary">
                  app: {effects.bundled_app.id}@{effects.bundled_app.version}
                </Badge>
              )}
            </div>
          )}
        </div>
        <div className="flex flex-wrap gap-1.5">
          {effects && effects.pure ? (
            <Badge tone="success">pure</Badge>
          ) : (
            effects?.declared_effects.map((effect) => (
              <Badge key={effect} tone={effectTone(effect)}>
                {effect}
              </Badge>
            ))
          )}
        </div>
        {effects?.pure && (
          <Hint>
            {isJa
              ? "外部作用を持たない純粋な Script tool です。同じ入力・バージョン・イメージで同じ結果を返します。"
              : "Pure Script tool with no external side effects. Returns the same result for the same input, version, and image."}
          </Hint>
        )}
      </div>

      <DataFlows toolId={toolId} version={version} />

      <div className="grid gap-2">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-sm font-medium text-foreground">
            {isJa ? "例テスト結果" : "Example test results"}
          </h3>
          {tests && (
            <Badge tone={tests.all_passed ? "success" : "danger"}>
              {tests.all_passed
                ? isJa
                  ? "全件合格"
                  : "All passed"
                : isJa
                  ? "失敗あり"
                  : "Has failures"}
            </Badge>
          )}
        </div>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{isJa ? "テスト名" : "Name"}</TableHead>
              <TableHead>{isJa ? "結果" : "Status"}</TableHead>
              <TableHead>
                {isJa ? "出力ダイジェスト" : "Output digest"}
              </TableHead>
              <TableHead>{isJa ? "エラー" : "Error"}</TableHead>
              <TableHead>{isJa ? "実行時刻" : "Ran at"}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {tests && tests.tests.length > 0 ? (
              tests.tests.map((receipt) => (
                <TableRow key={receipt.name}>
                  <TableCell className="font-mono text-xs">
                    {receipt.name}
                  </TableCell>
                  <TableCell>
                    <Badge tone={receipt.passed ? "success" : "danger"}>
                      {receipt.passed
                        ? isJa
                          ? "合格"
                          : "passed"
                        : isJa
                          ? "失敗"
                          : "failed"}
                    </Badge>
                  </TableCell>
                  <TableCell className="font-mono text-xs text-muted-foreground">
                    {receipt.output_digest ?? "—"}
                  </TableCell>
                  <TableCell className="text-xs text-destructive">
                    {receipt.error ?? "—"}
                  </TableCell>
                  <TableCell className="text-xs text-muted-foreground">
                    {receipt.ran_at}
                  </TableCell>
                </TableRow>
              ))
            ) : (
              <TableRow>
                <TableCell
                  colSpan={5}
                  className="text-xs text-muted-foreground"
                >
                  {isJa
                    ? "例テストの記録はありません。"
                    : "No example test receipts recorded."}
                </TableCell>
              </TableRow>
            )}
          </TableBody>
        </Table>
      </div>

      <form
        className="grid gap-3 rounded-md border border-border p-4"
        onSubmit={(e) => void handleTrySubmit(e)}
      >
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h3 className="text-sm font-medium text-foreground">
            {isJa ? "試す (Try it)" : "Try it"}
          </h3>
          <Hint>
            {isJa
              ? "aidash.script-runner を通じてモデル呼び出しなしで実行します。"
              : "Runs directly via aidash.script-runner without a model call."}
          </Hint>
        </div>
        <div className="grid gap-3 sm:grid-cols-2">
          <label className="grid gap-1 text-xs font-medium text-foreground">
            <span>Node</span>
            <Input
              value={effectiveNode}
              onChange={(event) => setNode(event.target.value)}
              placeholder="main"
              autoComplete="off"
            />
          </label>
          <label className="grid gap-1 text-xs font-medium text-foreground">
            <span>
              {isJa ? "冪等キー (任意)" : "Idempotency key (optional)"}
            </span>
            <Input
              value={idempotencyKey}
              onChange={(event) => setIdempotencyKey(event.target.value)}
              placeholder="req-001"
              autoComplete="off"
            />
          </label>
        </div>
        <label className="grid gap-1 text-xs font-medium text-foreground">
          <span>{isJa ? "入力 JSON" : "Input JSON"}</span>
          <Textarea
            className="font-mono text-xs"
            rows={6}
            value={jsonInput}
            onChange={(event) => setJsonInput(event.target.value)}
            spellCheck={false}
          />
        </label>
        <div className="flex flex-wrap items-center gap-2">
          <Button type="submit" size="sm" disabled={running}>
            {running ? (isJa ? "送信中…" : "Running…") : isJa ? "実行" : "Run"}
          </Button>
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={loading}
            onClick={() => void refreshInvocations()}
          >
            {isJa ? "履歴を更新" : "Refresh invocations"}
          </Button>
        </div>
        {runError && <Alert>{runError}</Alert>}
        {runResult && (
          <div className="grid gap-1 rounded-md border border-border bg-raised p-3 text-xs">
            <div className="flex flex-wrap items-center gap-2">
              <Badge tone={invocationTone(runResult.status)}>
                {runResult.status}
              </Badge>
              {runResult.deduplicated && (
                <Badge tone="neutral">
                  {isJa ? "重複排除済み" : "deduplicated"}
                </Badge>
              )}
              <span className="font-mono text-muted-foreground">
                invocation: {runResult.invocation_id}
              </span>
            </div>
            {runResult.image_digest && (
              <div className="font-mono text-muted-foreground">
                image: {runResult.image_digest}
              </div>
            )}
            {runResult.status === "succeeded" && (
              <pre className="max-h-40 overflow-auto rounded bg-surface p-2 font-mono text-[11px]">
                {JSON.stringify(runResult.output, null, 2)}
              </pre>
            )}
            {runResult.task_id && (
              <div className="font-mono text-muted-foreground">
                task: {runResult.task_id}
              </div>
            )}
            {runResult.error && (
              <div className="text-destructive">{runResult.error}</div>
            )}
          </div>
        )}
      </form>

      <div className="grid gap-2">
        <h3 className="text-sm font-medium text-foreground">
          {isJa ? "実行履歴" : "Invocation records"}
        </h3>
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>{isJa ? "ID" : "Invocation"}</TableHead>
              <TableHead>{isJa ? "状態" : "Status"}</TableHead>
              <TableHead>{isJa ? "呼び出し元" : "Caller"}</TableHead>
              <TableHead>Node</TableHead>
              <TableHead>
                {isJa ? "イメージダイジェスト" : "Image digest"}
              </TableHead>
              <TableHead>{isJa ? "冪等キー" : "Idempotency key"}</TableHead>
              <TableHead>{isJa ? "開始時刻" : "Started at"}</TableHead>
              <TableHead>{isJa ? "ログ" : "Logs"}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {invocations.length > 0 ? (
              invocations.map((inv) => {
                const logCount = Array.isArray(inv.logs) ? inv.logs.length : 0;
                const isExpanded = expandedLogsId === inv.id;
                return (
                  <TableRow key={inv.id}>
                    <TableCell className="font-mono text-xs">
                      {inv.id}
                    </TableCell>
                    <TableCell>
                      <Badge tone={invocationTone(inv.status)}>
                        {inv.status}
                      </Badge>
                      {inv.error && (
                        <div className="mt-1 text-xs text-destructive">
                          {inv.error}
                        </div>
                      )}
                    </TableCell>
                    <TableCell className="text-xs">{inv.caller_kind}</TableCell>
                    <TableCell className="text-xs">{inv.node}</TableCell>
                    <TableCell className="font-mono text-xs text-muted-foreground">
                      {inv.image_digest ?? "—"}
                    </TableCell>
                    <TableCell className="font-mono text-xs text-muted-foreground">
                      {inv.idempotency_key ?? "—"}
                    </TableCell>
                    <TableCell className="text-xs text-muted-foreground">
                      {inv.started_at}
                    </TableCell>
                    <TableCell className="text-xs">
                      {logCount > 0 ? (
                        <div className="grid gap-1">
                          <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            onClick={() =>
                              setExpandedLogsId(isExpanded ? null : inv.id)
                            }
                          >
                            {isExpanded
                              ? isJa
                                ? "閉じる"
                                : "Hide"
                              : `${logCount}`}
                          </Button>
                          {isExpanded && (
                            <pre className="max-h-40 overflow-auto rounded bg-surface p-2 font-mono text-[11px]">
                              {JSON.stringify(inv.logs, null, 2)}
                            </pre>
                          )}
                        </div>
                      ) : (
                        <span className="text-muted-foreground">—</span>
                      )}
                    </TableCell>
                  </TableRow>
                );
              })
            ) : (
              <TableRow>
                <TableCell
                  colSpan={8}
                  className="text-xs text-muted-foreground"
                >
                  {isJa
                    ? "実行履歴はありません。"
                    : "No invocation records yet."}
                </TableCell>
              </TableRow>
            )}
          </TableBody>
        </Table>
      </div>
    </section>
  );
}
