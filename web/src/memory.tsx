import { useTaskPickerPages } from "./task-picker-pages";
import { useState } from "react";
import {
  useInfiniteQuery,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import type { State, EntityRef } from "./types";
import { apiFetch, ApiError } from "./transport";
import { RefreshCw } from "lucide-react";
import { Button } from "./components/ui/button";
import { NativeSelect } from "./components/ui/native-select";
import { Field, Panel, useI18n } from "./ui";
import { Alert, Hint } from "./components/patterns";
import { MemoryLearning } from "./memory-learning";
import { MemoryGrantsPanel } from "./memory-promotion";

type Participant = {
  id: string;
  agent: EntityRef;
  revision: number;
};
type Assigned = { participant_id: string; participant_revision: number };
const post = <T,>(url: string, value: unknown) =>
  apiFetch<T>(url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(value),
  });
const refKey = (ref: EntityRef) => `${ref.id}@${ref.version}`;

/** Memory documents are written by Agents and Background learning. This view
 *  manages the logical Agents that own them. */
export function MemoryThread({
  data,
  thread,
}: {
  data: State;
  thread: string;
}) {
  const { locale, local } = useI18n();
  const ja = locale === "ja-JP";
  const text = (en: string, jp: string) => (ja ? jp : en);
  const client = useQueryClient();
  // Memory belongs to the Tenant of the signed-in Mapping; a Deployment
  // Administrator has no Tenant content authority and picks none (ADR 0102).
  const tenant = data.access.kind === "subject" ? data.access.tenant : "";
  const [participantId, setParticipantId] = useState("");
  const [agentKey, setAgentKey] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [retry, setRetry] = useState<{ url: string; body: unknown } | null>(
    null,
  );
  const [conflict, setConflict] = useState(false);
  const [taskId, setTaskId] = useState("");
  const taskPages = useTaskPickerPages(data, thread);
  const base = `/api/threads/${thread}/memory`;
  const agents = data.registry.filter((entry) => entry.kind === "agent");
  const participants = useInfiniteQuery({
    queryKey: ["memory", thread, "participants"],
    initialPageParam: "",
    queryFn: ({ pageParam }) =>
      apiFetch<{ items: Participant[]; next: string | null }>(
        `${base}/participants${pageParam ? `?after=${encodeURIComponent(pageParam)}` : ""}`,
      ),
    getNextPageParam: (page) => page.next || undefined,
    retry: false,
  });
  const allParticipants =
    participants.data?.pages.flatMap((page) => page.items) ?? [];
  const chosen = allParticipants.find(
    (participant) => participant.id === participantId,
  );
  const assignment = useQuery({
    queryKey: ["memory", thread, "assignment", taskId],
    queryFn: () =>
      apiFetch<{ task_revision: number; participant: Assigned | null }>(
        `/api/threads/${thread}/tasks/${taskId}/memory-participant`,
      ),
    enabled: !!taskId && !!chosen,
    retry: false,
  });
  const blocked = busy || retry !== null;
  async function send(url: string, body: unknown) {
    if (busy || (retry && (url !== retry.url || body !== retry.body))) return;
    setBusy(true);
    setError("");
    setConflict(false);
    setRetry({ url, body });
    try {
      await post<unknown>(url, body);
      setRetry(null);
      await client.invalidateQueries({ queryKey: ["memory", thread] });
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      if (e instanceof ApiError && e.status === 409) {
        setConflict(true);
        setRetry(null);
      }
    } finally {
      setBusy(false);
    }
  }
  const failures = [participants.error, assignment.error].filter(Boolean);
  return (
    <Panel
      title={text("Built-in Memory", "組み込みメモリ")}
      action={
        <Button
          variant="ghost"
          size="sm"
          type="button"
          disabled={blocked}
          onClick={() => {
            setConflict(false);
            void client.invalidateQueries({ queryKey: ["memory", thread] });
          }}
        >
          <RefreshCw aria-hidden />
          {text("Refresh", "再読み込み")}
        </Button>
      }
    >
      <Hint>
        {text(
          "Private memory belongs to a logical Agent in this Thread. Agents read and edit it with their Memory tools, and Background learning adds to it.",
          "プライベート記憶はこのThreadの論理Agentに属します。Agentがメモリのツールで読み書きし、バックグラウンド学習が内容を追加します。",
        )}
      </Hint>
      {tenant && (
        <>
          <MemoryLearning
            tenant={tenant}
            thread={thread}
            registry={data.registry}
          />
          <MemoryGrantsPanel thread={thread} />
        </>
      )}
      <div className="grid items-end gap-3 sm:grid-cols-2 lg:grid-cols-3">
        <Field label={text("Memory bank", "記憶の所有者")}>
          <NativeSelect
            value={participantId}
            disabled={blocked}
            onChange={(e) => {
              setParticipantId(e.target.value);
            }}
          >
            <option value="">
              {text("Choose a logical Agent", "論理Agentを選択")}
            </option>
            {allParticipants.map((value) => (
              <option key={value.id} value={value.id}>
                {refKey(value.agent)} · {value.id.slice(0, 8)} · r
                {value.revision}
              </option>
            ))}
          </NativeSelect>
        </Field>
        {chosen && (
          <p className="grid gap-0.5 text-xs">
            <span className="text-muted-foreground">
              {text("Accepted Agent", "受け入れ済みAgent")}
            </span>
            <span className="truncate font-mono text-foreground">
              {refKey(chosen.agent)}
            </span>
          </p>
        )}
      </div>
      {participants.hasNextPage && (
        <div>
          <Button
            variant="ghost"
            size="sm"
            type="button"
            disabled={participants.isFetchingNextPage}
            onClick={() => void participants.fetchNextPage()}
          >
            {text("More Agents", "Agentをさらに表示")}
          </Button>
        </div>
      )}
      <div className="flex flex-wrap items-end gap-2">
        <div className="w-full min-w-0 sm:w-72">
          <Field label={text("Agent version", "Agentのバージョン")}>
            <NativeSelect
              value={agentKey}
              disabled={blocked}
              onChange={(e) => setAgentKey(e.target.value)}
            >
              <option value="">{text("Choose an Agent", "Agentを選択")}</option>
              {agents.map((value) => (
                <option key={refKey(value)} value={refKey(value)}>
                  {local(value.name)} · {refKey(value)}
                </option>
              ))}
            </NativeSelect>
          </Field>
        </div>
        <Button
          variant="outline"
          type="button"
          disabled={blocked || !agentKey}
          onClick={() => {
            const value = agents.find((entry) => refKey(entry) === agentKey);
            if (value)
              void send(`${base}/participants`, {
                agent: { id: value.id, version: value.version },
              });
          }}
        >
          {text("Create empty logical Agent", "空の論理Agentを作成")}
        </Button>
        {chosen && (
          <Button
            variant="outline"
            type="button"
            disabled={blocked || !agentKey || refKey(chosen.agent) === agentKey}
            onClick={() => {
              const value = agents.find((entry) => refKey(entry) === agentKey);
              if (value)
                void send(`${base}/participants/${chosen.id}/upgrade`, {
                  agent: { id: value.id, version: value.version },
                  expected_revision: chosen.revision,
                });
            }}
          >
            {text(
              "Upgrade this Agent; preserve its memory",
              "このAgentを更新し、記憶を継続",
            )}
          </Button>
        )}
      </div>
      {chosen && (
        <div className="flex flex-wrap items-end gap-2">
          <div className="w-full min-w-0 sm:w-72">
            <Field label={text("Task", "タスク")}>
              <NativeSelect
                disabled={blocked}
                value={taskId}
                onChange={(e) => setTaskId(e.target.value)}
              >
                <option value="">{text("Choose a Task", "Taskを選択")}</option>
                {taskPages.tasks.map((task) => (
                  <option key={task.id} value={task.id}>
                    {task.title}
                  </option>
                ))}
              </NativeSelect>
            </Field>
          </div>
          {taskPages.more && (
            <Button
              variant="outline"
              type="button"
              disabled={taskPages.loading}
              onClick={taskPages.load}
            >
              {text("Show more tasks", "タスクをさらに表示")}
            </Button>
          )}
          {taskPages.error && (
            <p role="alert">
              {text("Unable to load tasks.", "タスクを読み込めませんでした。")}
            </p>
          )}
          <Button
            variant="outline"
            type="button"
            disabled={blocked || !taskId || !assignment.data}
            onClick={() => {
              if (assignment.data)
                void send(
                  `/api/threads/${thread}/tasks/${taskId}/memory-participant`,
                  {
                    task_revision: assignment.data.task_revision,
                    expected: assignment.data.participant,
                    target: {
                      participant_id: chosen.id,
                      participant_revision: chosen.revision,
                    },
                  },
                );
            }}
          >
            {text("Assign this Agent to the Task", "このAgentをTaskに割り当て")}
          </Button>
          {assignment.data?.participant && (
            <>
              <p className="self-center font-mono text-xs text-muted-foreground">
                {text("Current assignment", "現在の割当")}:{" "}
                {assignment.data.participant.participant_id.slice(0, 8)} · r
                {assignment.data.participant.participant_revision}
              </p>
              <Button
                variant="ghost"
                type="button"
                disabled={blocked}
                onClick={() =>
                  void send(
                    `/api/threads/${thread}/tasks/${taskId}/memory-participant`,
                    {
                      task_revision: assignment.data!.task_revision,
                      expected: assignment.data!.participant,
                      target: null,
                    },
                  )
                }
              >
                {text("Remove this assignment", "この割当を解除")}
              </Button>
            </>
          )}
        </div>
      )}
      {(error || failures.length > 0) && (
        <Alert>
          <div className="grid gap-2">
            <p>{error || failures.map((value) => String(value)).join(" · ")}</p>
            {conflict && (
              <p>
                {text(
                  "The observed revision changed. Refresh and review the new state before editing again.",
                  "確認したrevisionが変わりました。再読み込みして内容を確認し、改めて編集してください。",
                )}
              </p>
            )}
            {retry && (
              <div className="flex flex-wrap gap-2">
                <Button
                  variant="outline"
                  size="sm"
                  type="button"
                  disabled={busy}
                  onClick={() => void send(retry.url, retry.body)}
                >
                  {text("Retry the same operation", "同じ操作を再試行")}
                </Button>
                <Button
                  variant="ghost"
                  size="sm"
                  type="button"
                  disabled={busy}
                  onClick={() => {
                    setRetry(null);
                    void client.invalidateQueries({
                      queryKey: ["memory", thread],
                    });
                  }}
                >
                  {text(
                    "Dismiss retry and refresh recorded state",
                    "再試行を取り消して保存状態を確認",
                  )}
                </Button>
              </div>
            )}
          </div>
        </Alert>
      )}
    </Panel>
  );
}
