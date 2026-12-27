import { ReviewOverride } from "./completion-settings";
import { PlaybookPreview } from "./topology/playbook-view";
import { editablePlaybook, openDuties, openSeats } from "./topology/playbook";
import { useTaskModel } from "./task-model-fields";
import type { State } from "./types";
import type { TaskModelFields, TaskModel } from "./task-model";
/** Duties (#557): a Thread's Duties, "my Duties", and for holders
 *  of `duty.administer` every Duty of the Tenant. A Duty always
 *  acts as its Requester (ADR 0134), so only they edit or resume it. */
import { useMemo, useState, type ReactNode } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch, dashboardContext, transportGeneration } from "./transport";
import { scratchList, threadGet } from "./generated/aidash";
import { Field, Panel, useI18n } from "./ui";
import { Alert, Hint, Loading } from "./components/patterns";
import { Badge } from "./components/ui/badge";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import { Textarea } from "./components/ui/textarea";
import {
  definitionOf,
  emptyForm,
  eventLabel,
  fetchContiguousTail,
  formOf,
  formProblems,
  formatTime,
  formatWaitingDuration,
  haltText,
  mergeEventPages,
  oldestLoadedSeq,
  patchOf,
  targetLabel,
  dutyActions,
  redeliverBlockReason,
  tailRefreshPlan,
  threadDeletedCopy,
  tickLabel,
  triggerAllowsWhileBusy,
  clockSummary,
  triggerSummary,
  type FormProblem,
  type Duty,
  type DutyDetail,
  type DutyEvent,
  type DutyForm,
  type ScriptProgram,
  type WhileBusy,
} from "./duties-model";
import { DutyTemplateLine, PublishDutyTemplate } from "./duty-templates";

const copy = {
  "ja-JP": {
    title: "職務",
    mine: "自分の職務",
    tenant: "Tenant のすべての職務",
    hint: "職務は、設定した人（依頼者）として実行されます。その人の承認モード・承認ルール・接続が適用されます。実行ごとに新しいカードとスレッドが作成されます。",
    empty: "職務はありません。",
    create: "職務を設定",
    edit: "変更",
    save: "保存",
    cancel: "キャンセル",
    pause: "一時停止",
    resume: "再開",
    takeOver: "引き継いで再開",
    remove: "削除",
    runNow: "今すぐ実行",
    history: "履歴",
    next: "次回",
    requester: "依頼者",
    target: "仕事を担当するもの",
    targets: {
      agent: "Agent",
      playbook: "プレイブック",
      conductor: "Conductor（ゴールに合わせて担当を選ぶ）",
    } satisfies Record<DutyForm["target"], string>,
    choosePlaybook: "プレイブックを選択",
    conductorHint:
      "Conductor が、ゴールを達成するための進め方と担当を仕事ごとに決めます。開始の承認は求めません。費用はこの職務の予算から引かれ、結果はイベントとしてこの職務に戻ります。ゴールは毎回同じ文章です。イベントの内容は仕事の説明として渡されます。",
    conductorScriptHint:
      "Conductor の職務には Agent がないため、スクリプトは組み込みの Script Runner で動きます。",
    agentId: "Agent ID",
    agentVersion: "バージョン",
    newer: (version: string) => `新しいバージョン ${version} があります`,
    mission: "使命（毎回の仕事で依頼する内容）",
    procedure: "手順書（毎回の仕事で守るチェックリスト）",
    name: "名前",
    timing: "タイミング",
    cron: "cron 式",
    interval: "一定間隔",
    noTiming: "時刻では起動しない",
    expression: "cron 式（分 時 日 月 曜日）",
    timeZone: "タイムゾーン",
    everyMinutes: "間隔（分）",
    pauseAfterFailures: "何回続けて失敗したら一時停止するか（0 なら止めない）",
    thread: "職務の登録用スレッド",
    mode: "承認モード",
    defaultMode: "自分の既定",
    lateness: "許容する遅れ（分）",
    successor: "後継者のサブジェクト",
    nameSuccessor: "後継者を指名",
    confirmDelete: "この職務を削除しますか？",
    problems: {
      title: "名前を入力してください（200文字以内）",
      mission: "使命を入力してください",
      procedure: "手順書は16,000文字以内です",
      agent: "Agent とバージョンを入力してください",
      playbook: "プレイブックを選択してください",
      goal: "Conductor に任せるにはゴールが必要です",
      expression: "cron 式は5つのフィールドで書いてください",
      time_zone: "タイムゾーンを入力してください",
      interval: "間隔は1分から1年までです",
      lateness: "許容する遅れは1分から7日までです",
      failures: "一時停止までの失敗回数は0から1000までです",
      router: "ルーターのコードを入力してください（64 KiB以内）",
      watcher: "ウォッチャーのコードを入力してください（64 KiB以内）",
      watcher_interval: "ウォッチャーの間隔は1分から1年までです",
      script_tool:
        "Script tool は id@1.2.0 のように正確なバージョンで、重複なく指定してください",
    } satisfies Record<FormProblem, string>,
    status: {
      active: "有効",
      paused: "一時停止",
      stopped: "停止",
      ended: "終了",
    },
    byAgent: "Agent が登録",
    router: "ルーター（イベントごとの振り分けスクリプト）",
    watcher: "ウォッチャー（定期的に外部を確認するスクリプト）",
    scriptHint:
      'スクリプトはモデルを使わずに職務の Agent の実行環境で動きます。Python なら code_interpreter、シェルなら shell をこのノードでカタログ承認し、Agent に結び付けてください。ルーターは標準入力でイベントを読み、{"action":"drop"|"act"|"task"|"deliver"} を1つ出力します。task に "key" を付けると、同じキーの仕事が開いている間は新しく始めずにイベントを渡します。"conductor":{"goal":"…"} を付けると Conductor に任せます。ウォッチャーはイベントの JSON 配列を出力します（1回32件まで）。',
    language: "言語",
    scriptTool: "登録済みの Script tool",
    toolVersion: "Script tool（id@バージョン）",
    allowedTools: "コードから呼べる Script tool（id@バージョン、1行に1つ）",
    source: "コード",
    watcherEvery: "ウォッチャーの間隔（分）",
    watcherGap: "ウォッチャーの最短間隔（分）",
    watcherClock: "ウォッチャーの実行時刻",
    watcherWhileBusy: "仕事が実行中のウォッチャーイベント",
    versions: "スクリプトの履歴",
    nextWatch: "次のウォッチャー実行",
  },
  "en-US": {
    title: "Duties",
    mine: "My Duties",
    tenant: "All Duties of the Tenant",
    hint: "A Duty runs as the person who set it up, its Requester, with their Approval Mode, Approval Rules and connections. Each invocation opens a new Card and Thread.",
    empty: "No Duties.",
    create: "Register a Duty",
    edit: "Edit",
    save: "Save",
    cancel: "Cancel",
    pause: "Pause",
    resume: "Resume",
    takeOver: "Take over and resume",
    remove: "Delete",
    runNow: "Run now",
    history: "History",
    next: "Next",
    requester: "Requester",
    target: "Who carries out the work",
    targets: {
      agent: "Agent",
      playbook: "Playbook",
      conductor: "Conductor (chooses the team for the Goal)",
    } satisfies Record<DutyForm["target"], string>,
    choosePlaybook: "Choose a Playbook",
    conductorHint:
      "For each piece of work the Conductor decides how to reach the Goal and who does it. It does not ask you to approve the start. The cost counts against this Duty's Budget, and the result comes back to the Duty as an event. The Goal is the same text every time; an event's data goes into the work's description.",
    conductorScriptHint:
      "A Duty for the Conductor has no Agent, so its scripts run in the built-in Script Runner.",
    agentId: "Agent ID",
    agentVersion: "Version",
    newer: (version: string) => `Version ${version} is available`,
    mission: "Mission (asked of every Task)",
    procedure: "Procedure (the checklist every Task follows)",
    name: "Name",
    timing: "Timing",
    cron: "Cron expression",
    interval: "Fixed interval",
    noTiming: "No time trigger",
    expression: "Cron expression (minute hour day month weekday)",
    timeZone: "Time zone",
    everyMinutes: "Every (minutes)",
    pauseAfterFailures:
      "Pause after this many failed Tasks in a row (0: never)",
    thread: "Registration Thread",
    mode: "Approval Mode",
    defaultMode: "My default",
    lateness: "Maximum lateness (minutes)",
    successor: "Successor subject",
    nameSuccessor: "Name successor",
    confirmDelete: "Delete this Duty?",
    problems: {
      title: "Enter a name of up to 200 characters",
      mission: "Enter the mission",
      procedure: "A procedure has at most 16,000 characters",
      agent: "Enter the Agent and its version",
      playbook: "Choose a Playbook",
      goal: "The Conductor needs a Goal",
      expression: "A cron expression has five fields",
      time_zone: "Enter a time zone",
      interval: "The interval is between 1 minute and 1 year",
      lateness: "Lateness is between 1 minute and 7 days",
      failures: "The failures before a pause are 0 to 1000",
      router: "Enter the Router's code (at most 64 KiB)",
      watcher: "Enter the Watcher's code (at most 64 KiB)",
      watcher_interval: "A Watcher runs every minute to once a year",
      script_tool:
        "Name each Script tool once, by an exact version such as id@1.2.0",
    } satisfies Record<FormProblem, string>,
    status: {
      active: "Active",
      paused: "Paused",
      stopped: "Stopped",
      ended: "Ended",
    },
    byAgent: "Registered by an Agent",
    router: "Router (a script that routes each event)",
    watcher: "Watcher (a script that polls an outside service)",
    scriptHint:
      'Scripts run without a model, in the Duty\'s Agent\'s execution environment. Approve code_interpreter (Python) or shell for this Node in the Catalog and bind it to the Agent. A Router reads the event on stdin and prints one {"action":"drop"|"act"|"task"|"deliver"}. A task with a "key" goes to the open work with that key instead of starting more, and one with "conductor":{"goal":"…"} goes to the Conductor. A Watcher prints a JSON array of events (32 per run at most).',
    language: "Language",
    scriptTool: "Registered Script tool",
    toolVersion: "Script tool (id@version)",
    allowedTools: "Script tools the code may call (id@version, one per line)",
    source: "Code",
    watcherEvery: "Watcher every (minutes)",
    watcherGap: "Shortest time between Watcher runs (minutes)",
    watcherClock: "Watcher runs",
    watcherWhileBusy: "While a Task is open (Watcher events)",
    versions: "Script versions",
    nextWatch: "Next Watcher run",
  },
};

type Scope =
  | { kind: "thread"; thread: string }
  | { kind: "mine" }
  | { kind: "tenant" };

const json = (body: unknown): RequestInit => ({
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify(body),
});

/** How often a mounted Duty list and history refresh. */
const DUTY_REFRESH_MS = 15_000;

function listUrl(scope: Scope): string {
  if (scope.kind === "thread")
    return `/api/threads/${encodeURIComponent(scope.thread)}/duties`;
  return `/api/duties?scope=${scope.kind}`;
}

export function DutiesPanel({
  data,
  scope,
  administrator = false,
  initialDuty = null,
}: {
  data: State;
  scope: Scope;
  initialDuty?: string | null;
  /** The viewer holds `duty.administer` and may list the whole Tenant. */
  administrator?: boolean;
}) {
  const { locale } = useI18n();
  const words = copy[locale];
  const ja = locale === "ja-JP";
  const client = useQueryClient();
  const [showTenant, setShowTenant] = useState<boolean>();
  const all = administrator && (showTenant ?? !!initialDuty);
  const shown: Scope =
    scope.kind === "mine" && all ? { kind: "tenant" } : scope;
  const key = ["duties", shown];
  // The scheduler changes next times, history and stops on its own, so a
  // mounted list follows it as the bell's notices do.
  const list = useQuery({
    queryKey: key,
    queryFn: () => apiFetch<Duty[]>(listUrl(shown)),
    retry: false,
    refetchInterval: DUTY_REFRESH_MS,
  });
  const [selected, setSelected] = useState(initialDuty);
  const [editing, setEditing] = useState<Duty | "new" | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const timeZone = useMemo(
    () => Intl.DateTimeFormat().resolvedOptions().timeZone,
    [],
  );
  async function act(run: () => Promise<unknown>) {
    if (busy) return;
    setBusy(true);
    setError("");
    try {
      // Takeover can commit before resume refuses. Refresh the committed
      // state even when the action ends with an error.
      await run().finally(() =>
        Promise.all([
          client.invalidateQueries({ queryKey: ["duties"] }),
          client.invalidateQueries({ queryKey: ["duty"] }),
          client.invalidateQueries({ queryKey: ["duty-notices"] }),
        ]),
      );
    } catch (reason) {
      setError(String(reason));
    } finally {
      setBusy(false);
    }
  }
  return (
    <Panel title={scope.kind === "thread" ? words.title : words.mine}>
      <Hint>{words.hint}</Hint>
      {scope.kind === "mine" && administrator && (
        <label className="flex items-center gap-2 text-sm">
          <input
            type="checkbox"
            checked={all}
            onChange={(event) => setShowTenant(event.target.checked)}
          />
          {words.tenant}
        </label>
      )}
      {error && <Alert>{error}</Alert>}
      {list.isError && <Alert>{String(list.error)}</Alert>}
      {list.isLoading && <Loading />}
      {list.data?.length === 0 && <Hint>{words.empty}</Hint>}
      <ul className="divide-y divide-border">
        {list.data?.map((duty) => (
          <li key={duty.id} className="grid gap-2 py-3">
            <div className="flex flex-wrap items-center gap-2">
              <button
                type="button"
                className="text-left text-sm font-medium underline-offset-2 hover:underline"
                onClick={() =>
                  setSelected(selected === duty.id ? null : duty.id)
                }
              >
                {duty.title}
              </button>
              <Badge
                variant={duty.status === "active" ? "secondary" : "outline"}
              >
                {words.status[duty.status]}
              </Badge>
              {duty.created_by_run_id && (
                <Badge variant="outline">{words.byAgent}</Badge>
              )}
            </div>
            <div className="text-xs text-muted-foreground">
              {triggerSummary(duty.trigger, ja)} · {words.next}:{" "}
              {formatTime(duty.next_scheduled_at, locale, timeZone)} ·{" "}
              {targetLabel(duty)}
              {!duty.mine && ` · ${words.requester}: ${duty.requester}`}
            </div>
            {duty.halt && duty.halt !== "paused" && (
              <Hint>{haltText(duty.halt, duty.halt_reason, ja)}</Hint>
            )}
            {duty.thread_deleted && (
              <Hint>{ja ? threadDeletedCopy.ja : threadDeletedCopy.en}</Hint>
            )}
            <div className="flex flex-wrap gap-2">
              {dutyActions(duty).edit && (
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() => setEditing(duty)}
                >
                  {words.edit}
                </Button>
              )}
              {dutyActions(duty).pause && (
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() =>
                    void act(() =>
                      apiFetch(`/api/duties/${duty.id}/pause`, json({})),
                    )
                  }
                >
                  {words.pause}
                </Button>
              )}
              {dutyActions(duty).resume && (
                <Button
                  size="sm"
                  variant="outline"
                  disabled={busy}
                  onClick={() =>
                    void act(async () => {
                      // A successor takes the Duty over first, then resumes
                      // it as its Requester (#991). If resuming refuses, it
                      // stays theirs, paused, for them to edit.
                      if (dutyActions(duty).resume === "takeOver") {
                        await apiFetch(
                          `/api/duties/${duty.id}/take-over`,
                          json({}),
                        );
                      }
                      return apiFetch(
                        `/api/duties/${duty.id}/resume`,
                        json({}),
                      );
                    })
                  }
                >
                  {dutyActions(duty).resume === "resume"
                    ? words.resume
                    : words.takeOver}
                </Button>
              )}
              <Button
                size="sm"
                variant="outline"
                disabled={busy}
                onClick={() =>
                  void act(() =>
                    apiFetch(`/api/duties/${duty.id}/run-now`, json({})),
                  )
                }
              >
                {words.runNow}
              </Button>
              {dutyActions(duty).remove && (
                <Button
                  size="sm"
                  variant="ghost"
                  disabled={busy}
                  onClick={() => {
                    if (window.confirm(words.confirmDelete))
                      void act(() =>
                        apiFetch(`/api/duties/${duty.id}`, {
                          method: "DELETE",
                        }),
                      );
                  }}
                >
                  {words.remove}
                </Button>
              )}
            </div>
            {selected === duty.id && (
              <DutyHistory
                id={duty.id}
                timeZone={timeZone}
                onSuccessor={(subject) =>
                  void act(() =>
                    apiFetch(
                      `/api/duties/${duty.id}/successor`,
                      json({ subject }),
                    ),
                  )
                }
              />
            )}
          </li>
        ))}
      </ul>
      {editing ? (
        <DutyEditor
          data={data}
          thread={
            editing === "new"
              ? scope.kind === "thread"
                ? scope.thread
                : ""
              : editing.thread_id
          }
          saved={
            editing === "new" ? undefined : (editing.task_model ?? undefined)
          }
          key={editing === "new" ? "new" : editing.id}
          initial={editing === "new" ? emptyForm(timeZone) : formOf(editing)}
          busy={busy}
          onCancel={() => setEditing(null)}
          onSave={(form, run) =>
            void act(() =>
              run(async (fields) => {
                if (editing === "new") {
                  if (scope.kind !== "thread") return;
                  await apiFetch(
                    listUrl(scope),
                    json({ ...definitionOf(form), ...fields }),
                  );
                } else {
                  await apiFetch(`/api/duties/${editing.id}`, {
                    method: "PATCH",
                    headers: { "content-type": "application/json" },
                    body: JSON.stringify({
                      ...patchOf(form, editing),
                      task_model: fields.task_model ?? null,
                    }),
                  });
                }
                setEditing(null);
              }),
            )
          }
        />
      ) : (
        scope.kind === "thread" && (
          <Button
            className="justify-self-start"
            disabled={busy}
            onClick={() => setEditing("new")}
          >
            {words.create}
          </Button>
        )
      )}
    </Panel>
  );
}

function DutyHistory({
  id,
  timeZone,
  onSuccessor,
}: {
  id: string;
  timeZone: string;
  onSuccessor: (subject: string) => void;
}) {
  const { locale } = useI18n();
  const words = copy[locale];
  const ja = locale === "ja-JP";
  const client = useQueryClient();
  const [successor, setSuccessor] = useState("");
  const detail = useQuery({
    queryKey: ["duty", id],
    queryFn: () => apiFetch<DutyDetail>(`/api/duties/${id}`),
    retry: false,
    refetchInterval: DUTY_REFRESH_MS,
  });
  if (detail.isError) return <Alert>{String(detail.error)}</Alert>;
  if (!detail.data) return <Loading />;
  const { duty, ticks, newer_agent_version, may_administer } = detail.data;
  return (
    <div className="grid gap-2 rounded-md border border-border p-3">
      <p className="whitespace-pre-wrap text-sm">{duty.mission}</p>
      {duty.playbook && <PlaybookPreview reference={duty.playbook} />}
      {duty.procedure && (
        <p className="whitespace-pre-wrap text-xs text-faint">
          {duty.procedure}
        </p>
      )}
      <Hint>
        {words.thread}: <span className="font-mono">{duty.thread_id}</span>
      </Hint>
      {newer_agent_version && duty.mine && (
        <Hint>{words.newer(newer_agent_version)}</Hint>
      )}
      <DutyTemplateLine
        detail={detail.data}
        onUpdated={() => {
          void client.invalidateQueries({ queryKey: ["duty", id] });
          void client.invalidateQueries({ queryKey: ["duties"] });
        }}
      />
      {duty.mine && (
        <div>
          <PublishDutyTemplate duty={duty} />
        </div>
      )}
      {may_administer && duty.halt === "requester_left" && (
        <form
          className="flex flex-wrap items-end gap-2"
          onSubmit={(event) => {
            event.preventDefault();
            if (successor.trim()) onSuccessor(successor.trim());
          }}
        >
          <Field label={words.successor}>
            <Input
              value={successor}
              onChange={(event) => setSuccessor(event.target.value)}
            />
          </Field>
          <Button size="sm" type="submit">
            {words.nameSuccessor}
          </Button>
        </form>
      )}
      {(duty.router_tool || duty.router) && (
        <Hint>
          {words.router}: {duty.router_tool ?? duty.router?.language}
        </Hint>
      )}
      {duty.watcher && (
        <Hint>
          {words.watcher}: {duty.watcher_tool ?? duty.watcher.script?.language}{" "}
          ·{" "}
          {triggerSummary(
            { kind: "interval", every_seconds: duty.watcher.every_seconds },
            ja,
          )}{" "}
          · {words.nextWatch}:{" "}
          {formatTime(duty.watcher_next_at ?? null, locale, timeZone)}
        </Hint>
      )}
      <DutyTriggers
        key={duty.id}
        duty={duty.id}
        canEdit={detail.data.may_edit}
        canRedeliver={duty.mine || detail.data.may_administer}
        waitingCount={detail.data.waiting_count ?? 0}
        oldestWaitingAt={detail.data.oldest_waiting_at ?? null}
        timeZone={timeZone}
      />
      {(detail.data.script_versions ?? []).length > 0 && (
        <>
          <h4 className="text-xs font-medium text-faint">{words.versions}</h4>
          <ul className="grid gap-1 text-xs">
            {(detail.data.script_versions ?? []).map((version) => (
              <li key={version.id} className="flex flex-wrap gap-2">
                <span className="font-mono tabular">
                  {formatTime(version.created_at, locale, timeZone)}
                </span>
                <Badge>
                  {version.role === "router" ? words.router : words.watcher}
                </Badge>
                <span>
                  {version.tool ?? version.language} · {version.author}
                </span>
              </li>
            ))}
          </ul>
        </>
      )}
      <h4 className="text-xs font-medium text-faint">{words.history}</h4>
      <ul className="grid gap-1 text-xs">
        {ticks.map((tick) => (
          <li key={tick.id} className="flex flex-wrap gap-2">
            <span className="font-mono tabular">
              {formatTime(tick.scheduled_at, locale, timeZone)}
            </span>
            <span>{tickLabel(tick, ja)}</span>
          </li>
        ))}
      </ul>
    </div>
  );
}

type DutyTrigger = {
  id: string;
  kind: "webhook" | "duty_completed" | "node_event" | "topic";
  source_duty_id?: string;
  /** The only Node a `node_event` trigger takes events from, if any. */
  from_node?: string;
  node?: string;
  topic?: string;
  while_busy?: WhileBusy;
  allow_own_events?: boolean;
  url: string | null;
  secret: string | null;
  /** Whether a webhook has a signing secret; without one it refuses requests. */
  secret_issued?: boolean | null;
  /** Where another Node sends a `node_event` trigger's events (#1013). */
  node_id?: string | null;
};

/** A Duty's triggers besides the clock and the events they brought (#1011, #1656).
 *  A webhook's signing secret is shown once, on creation or replacement. The
 *  Tenant Configurator adds a webhook without one, so a person issues it here
 *  (#1675). */
function DutyTriggers({
  duty,
  canEdit,
  canRedeliver,
  waitingCount,
  oldestWaitingAt,
  timeZone,
}: {
  duty: string;
  canEdit: boolean;
  canRedeliver: boolean;
  waitingCount: number;
  oldestWaitingAt: string | null;
  timeZone: string;
}) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const client = useQueryClient();
  const [created, setCreated] = useState<DutyTrigger | null>(null);
  const [source, setSource] = useState("");
  const [fromNode, setFromNode] = useState("");
  const [topicNode, setTopicNode] = useState("");
  const [topicName, setTopicName] = useState("");
  const [whileBusy, setWhileBusy] = useState<WhileBusy>("skip");
  const [allowOwnEvents, setAllowOwnEvents] = useState(false);
  const [outcomeFilter, setOutcomeFilter] = useState<string>("all");
  const [targetFloorSeq, setTargetFloorSeq] = useState<number | null>(null);
  const [hasMoreOlder, setHasMoreOlder] = useState(true);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const [error, setError] = useState("");
  const triggers = useQuery({
    queryKey: ["duty-triggers", duty],
    queryFn: () => apiFetch<DutyTrigger[]>(`/api/duties/${duty}/triggers`),
    retry: false,
  });
  const events = useQuery({
    queryKey: ["duty-events", duty],
    queryFn: () => apiFetch<DutyEvent[]>(`/api/duties/${duty}/events`),
    retry: false,
    refetchInterval: DUTY_REFRESH_MS,
  });
  const headEvents = events.data ?? [];
  const tailPlan = tailRefreshPlan(headEvents, targetFloorSeq);
  const tailQuery = useQuery({
    queryKey: [
      "duty-events-tail",
      duty,
      tailPlan.headTopSeq,
      tailPlan.headMinSeq,
      targetFloorSeq,
    ],
    enabled: tailPlan.needed,
    placeholderData: (prev) => prev,
    queryFn: () => {
      if (tailPlan.headMinSeq === null || targetFloorSeq === null) {
        return Promise.resolve([] as DutyEvent[]);
      }
      return fetchContiguousTail(
        tailPlan.headMinSeq,
        targetFloorSeq,
        (beforeSeq) =>
          apiFetch<DutyEvent[]>(
            `/api/duties/${duty}/events?before_seq=${beforeSeq}`,
          ),
      );
    },
    retry: false,
  });
  async function change(run: () => Promise<unknown>) {
    setError("");
    try {
      await run();
      await Promise.all([
        client.invalidateQueries({ queryKey: ["duty-triggers", duty] }),
        client.invalidateQueries({ queryKey: ["duty-events", duty] }),
        client.invalidateQueries({ queryKey: ["duty", duty] }),
      ]);
    } catch (reason) {
      setError(String(reason));
    }
  }
  const words = ja
    ? {
        triggers: "起動条件",
        webhook: "webhook",
        completed: "別の職務の仕事が終わったとき",
        topicTrigger: "トピック購読",
        topicNode: "ノード名",
        topic: "トピック名",
        addTopic: "トピック起動条件を追加",
        whileBusy: "実行中の扱い",
        whileBusyOptions: {
          skip: "スキップ",
          all: "すべて待機",
          latest_per_key: "キーごとに最新を保持 (トピックのみ)",
        },
        latestPerKeyTopicOnly:
          "「キーごとに最新を保持」はトピック起動条件専用です。webhook・完了・ノードイベントを追加するには別の扱いを選んでください。",
        allowOwn: "自己イベントを許可",
        addWebhook: "webhook を追加",
        replaceSecret: "署名用シークレットを交換",
        issueSecret: "署名用シークレットを発行",
        secretMissing:
          "署名用シークレットが未発行のため、届いたリクエストはすべて拒否されます。発行した値を送信側に設定してください。",
        addCompleted: "追加",
        source: "元の職務の ID",
        nodeEvent: "別のノードからのイベント",
        addNodeEvent: "ノードからのイベントを追加",
        fromNode: "送信元ノード（省略可）",
        nodeEventHint:
          "送信側には、このノードのアドレスと起動条件の ID を伝えてください。イベントはデータとして読まれ、依頼者にはなりません。",
        secretOnce:
          "署名用の秘密の値です。この画面を閉じると二度と表示されません。送信側で HMAC-SHA256 の署名（X-Hub-Signature-256: sha256=…）に使ってください。",
        remove: "削除",
        events: "イベント履歴",
        waitingSummary: (count: number, oldest: string, duration: string) =>
          `待機中 ${count} 件${oldest ? ` · 最古: ${oldest}${duration ? ` (${duration})` : ""}` : ""}`,
        outcomeFilter: "状態で絞り込み",
        allOutcomes: "すべて",
        redeliver: "再配信",
        redeliveredFrom: "再配信元",
        loadOlder: "古いイベントを読み込む",
        redeliverBlocked: {
          chain_too_deep: "再配信不可: 最大連鎖深度（8）を超えています",
          quota_discarded:
            "再配信不可: ストレージ容量上限により本文が破棄されました",
        },
        payloadHidden: "本文はアクセス確認後に表示",
      }
    : {
        triggers: "Triggers",
        webhook: "webhook",
        completed: "When another Duty's Task ends",
        topicTrigger: "Topic",
        topicNode: "Node name",
        topic: "Topic",
        addTopic: "Add topic trigger",
        whileBusy: "While busy",
        whileBusyOptions: {
          skip: "Skip",
          all: "Queue all",
          latest_per_key: "Latest per key (topic only)",
        },
        latestPerKeyTopicOnly:
          "Latest per key is only valid for Topic triggers; choose Skip or Queue all for webhook, completion, or Node triggers.",
        allowOwn: "Allow own events",
        addWebhook: "Add a webhook",
        replaceSecret: "Replace signing secret",
        issueSecret: "Issue signing secret",
        secretMissing:
          "This webhook refuses every request until you issue its signing secret and set it at the sender.",
        addCompleted: "Add",
        source: "Source Duty ID",
        nodeEvent: "Event from another Node",
        addNodeEvent: "Add a Node event trigger",
        fromNode: "Sending Node (optional)",
        nodeEventHint:
          "Give the sender this Node's address and the trigger's ID. Its events are read as data and never become the requester.",
        secretOnce:
          "The signing secret, shown only now. Sign each request body with HMAC-SHA256 and send it as X-Hub-Signature-256: sha256=…",
        remove: "Delete",
        events: "Events",
        waitingSummary: (count: number, oldest: string, duration: string) =>
          `${count} waiting${oldest ? ` · oldest: ${oldest}${duration ? ` (${duration})` : ""}` : ""}`,
        outcomeFilter: "Filter outcomes",
        allOutcomes: "All",
        redeliver: "Redeliver",
        redeliveredFrom: "redelivered from",
        loadOlder: "Load older events",
        redeliverBlocked: {
          chain_too_deep: "Cannot redeliver: exceeded maximum chain depth of 8",
          quota_discarded:
            "Cannot redeliver: payload discarded due to storage quota",
        },
        payloadHidden: "payload hidden until node.read passes",
      };
  const topicOnlyBusy = !triggerAllowsWhileBusy("webhook", whileBusy);
  const allEvents = mergeEventPages(headEvents, tailQuery.data ?? []);
  const visibleEvents = allEvents.filter(
    (event) => outcomeFilter === "all" || event.outcome === outcomeFilter,
  );
  const oldestSeq = oldestLoadedSeq(allEvents);
  const canLoadOlder =
    hasMoreOlder &&
    oldestSeq !== null &&
    (headEvents.length >= 50 || (tailQuery.data?.length ?? 0) > 0);
  async function loadOlder() {
    if (loadingOlder || oldestSeq === null) return;
    setLoadingOlder(true);
    setError("");
    try {
      const page = await apiFetch<DutyEvent[]>(
        `/api/duties/${duty}/events?before_seq=${oldestSeq}`,
      );
      if (page.length < 50) setHasMoreOlder(false);
      if (page.length > 0) {
        const combinedTail = mergeEventPages(tailQuery.data ?? [], page);
        const newFloor = oldestLoadedSeq(page) ?? oldestSeq;
        client.setQueryData(
          [
            "duty-events-tail",
            duty,
            tailPlan.headTopSeq,
            tailPlan.headMinSeq,
            newFloor,
          ],
          combinedTail,
        );
        setTargetFloorSeq(newFloor);
      }
    } catch (reason) {
      setError(String(reason));
    } finally {
      setLoadingOlder(false);
    }
  }
  return (
    <div className="grid gap-2">
      <h4 className="text-xs font-medium text-faint">{words.triggers}</h4>
      {(error || tailQuery.isError) && (
        <Alert>{error || String(tailQuery.error)}</Alert>
      )}
      <ul className="grid gap-1 text-xs">
        {(triggers.data ?? []).map((trigger) => (
          <li key={trigger.id} className="flex flex-wrap items-center gap-2">
            <Badge>
              {trigger.kind === "webhook"
                ? words.webhook
                : trigger.kind === "node_event"
                  ? words.nodeEvent
                  : trigger.kind === "topic"
                    ? words.topicTrigger
                    : words.completed}
            </Badge>
            <span className="min-w-0 break-all font-mono">
              {trigger.kind === "node_event"
                ? `${trigger.node_id ?? ""} · ${trigger.id}${trigger.from_node ? ` ← ${trigger.from_node}` : ""}`
                : trigger.kind === "topic"
                  ? `${trigger.node ?? ""} / ${trigger.topic ?? ""}`
                  : (trigger.url ?? trigger.source_duty_id)}
            </span>
            {trigger.while_busy && trigger.while_busy !== "skip" && (
              <Badge>{trigger.while_busy}</Badge>
            )}
            {trigger.allow_own_events && <Badge>{words.allowOwn}</Badge>}
            {canEdit && trigger.kind === "webhook" && (
              <Button
                size="sm"
                variant="ghost"
                onClick={() =>
                  void change(async () => {
                    setCreated(null);
                    const replaced = await apiFetch<DutyTrigger>(
                      `/api/duties/${duty}/triggers/${trigger.id}/replace-secret`,
                      { method: "POST" },
                    );
                    setCreated(replaced);
                  })
                }
              >
                {trigger.secret_issued === false
                  ? words.issueSecret
                  : words.replaceSecret}
              </Button>
            )}
            {canEdit && (
              <Button
                size="sm"
                variant="ghost"
                onClick={() =>
                  void change(() =>
                    apiFetch(`/api/duties/${duty}/triggers/${trigger.id}`, {
                      method: "DELETE",
                    }),
                  )
                }
              >
                {words.remove}
              </Button>
            )}
            {trigger.kind === "webhook" && trigger.secret_issued === false && (
              <Hint>{words.secretMissing}</Hint>
            )}
          </li>
        ))}
      </ul>
      {created?.secret && (
        <Hint role="status">
          {words.secretOnce}{" "}
          <span className="break-all font-mono">{created.secret}</span>
        </Hint>
      )}
      {canEdit && (
        <div className="grid gap-2">
          <div className="flex flex-wrap items-end gap-2">
            <Field label={words.whileBusy}>
              <NativeSelect
                aria-label={words.whileBusy}
                value={whileBusy}
                onChange={(event) =>
                  setWhileBusy(event.target.value as WhileBusy)
                }
              >
                <option value="skip">{words.whileBusyOptions.skip}</option>
                <option value="all">{words.whileBusyOptions.all}</option>
                <option value="latest_per_key">
                  {words.whileBusyOptions.latest_per_key}
                </option>
              </NativeSelect>
            </Field>
            <label className="flex items-center gap-1 text-xs">
              <input
                type="checkbox"
                checked={allowOwnEvents}
                onChange={(event) => setAllowOwnEvents(event.target.checked)}
              />
              {words.allowOwn}
            </label>
          </div>
          <div className="flex flex-wrap items-end gap-2">
            <Button
              size="sm"
              disabled={topicOnlyBusy}
              onClick={() =>
                void change(async () =>
                  setCreated(
                    await apiFetch<DutyTrigger>(
                      `/api/duties/${duty}/triggers`,
                      json({
                        kind: "webhook",
                        while_busy: whileBusy,
                        allow_own_events: allowOwnEvents,
                      }),
                    ),
                  ),
                )
              }
            >
              {words.addWebhook}
            </Button>
            <Field label={`${words.completed} · ${words.source}`}>
              <Input
                className="font-mono"
                value={source}
                onChange={(event) => setSource(event.target.value)}
              />
            </Field>
            <Button
              size="sm"
              disabled={!source.trim() || topicOnlyBusy}
              onClick={() =>
                void change(() =>
                  apiFetch(
                    `/api/duties/${duty}/triggers`,
                    json({
                      kind: "duty_completed",
                      source_duty_id: source.trim(),
                      while_busy: whileBusy,
                      allow_own_events: allowOwnEvents,
                    }),
                  ),
                )
              }
            >
              {words.addCompleted}
            </Button>
            <Field label={`${words.nodeEvent} · ${words.fromNode}`}>
              <Input
                className="font-mono"
                value={fromNode}
                placeholder="aidash://…"
                onChange={(event) => setFromNode(event.target.value)}
              />
            </Field>
            <Button
              size="sm"
              disabled={topicOnlyBusy}
              onClick={() =>
                void change(() =>
                  apiFetch(
                    `/api/duties/${duty}/triggers`,
                    json({
                      ...(fromNode.trim()
                        ? { kind: "node_event", from_node: fromNode.trim() }
                        : { kind: "node_event" }),
                      while_busy: whileBusy,
                      allow_own_events: allowOwnEvents,
                    }),
                  ),
                )
              }
            >
              {words.addNodeEvent}
            </Button>
          </div>
          {topicOnlyBusy && <Hint>{words.latestPerKeyTopicOnly}</Hint>}
          <div className="flex flex-wrap items-end gap-2">
            <Field label={`${words.topicTrigger} · ${words.topicNode}`}>
              <Input
                className="font-mono"
                value={topicNode}
                placeholder="quiet-falcon-4f8k2m1z"
                onChange={(event) => setTopicNode(event.target.value)}
              />
            </Field>
            <Field label={`${words.topicTrigger} · ${words.topic}`}>
              <Input
                className="font-mono"
                value={topicName}
                placeholder="builds"
                onChange={(event) => setTopicName(event.target.value)}
              />
            </Field>
            <Button
              size="sm"
              disabled={!topicNode.trim() || !topicName.trim()}
              onClick={() =>
                void change(() =>
                  apiFetch(
                    `/api/duties/${duty}/triggers`,
                    json({
                      kind: "topic",
                      node: topicNode.trim(),
                      topic: topicName.trim(),
                      while_busy: whileBusy,
                      allow_own_events: allowOwnEvents,
                    }),
                  ),
                )
              }
            >
              {words.addTopic}
            </Button>
          </div>
        </div>
      )}
      {canEdit &&
        (triggers.data ?? []).some(
          (trigger) => trigger.kind === "node_event",
        ) && <Hint>{words.nodeEventHint}</Hint>}
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex flex-wrap items-center gap-2">
          <h4 className="text-xs font-medium text-faint">{words.events}</h4>
          {waitingCount > 0 && (
            <Badge role="status">
              {words.waitingSummary(
                waitingCount,
                oldestWaitingAt
                  ? formatTime(oldestWaitingAt, locale, timeZone)
                  : "",
                formatWaitingDuration(oldestWaitingAt, ja),
              )}
            </Badge>
          )}
        </div>
        <NativeSelect
          aria-label={words.outcomeFilter}
          value={outcomeFilter}
          onChange={(event) => setOutcomeFilter(event.target.value)}
        >
          <option value="all">{words.allOutcomes}</option>
          <option value="pending">pending</option>
          <option value="started">started</option>
          <option value="delivered">delivered</option>
          <option value="failed">failed</option>
          <option value="skipped">skipped</option>
          <option value="filtered">filtered</option>
          <option value="superseded">superseded</option>
          <option value="routing">routing</option>
          <option value="dropped">dropped</option>
          <option value="acted">acted</option>
        </NativeSelect>
      </div>
      <ul className="grid gap-1 text-xs">
        {visibleEvents.map((event) => {
          const blockReason = redeliverBlockReason(event);
          return (
            <li
              key={event.id}
              data-event-id={event.id}
              className="flex flex-wrap items-center gap-2"
            >
              <span className="font-mono tabular">
                {formatTime(event.received_at, locale, timeZone)}
              </span>
              <span className="font-mono text-faint">{event.id}</span>
              {event.source && <Badge>{event.source}</Badge>}
              {event.topic && <span className="font-mono">{event.topic}</span>}
              {event.event_key && (
                <span className="font-mono text-faint">
                  [{event.event_key}]
                </span>
              )}
              <span>{eventLabel(event, ja)}</span>
              {event.redelivered_from && (
                <span className="font-mono text-faint">
                  ({words.redeliveredFrom}: {event.redelivered_from})
                </span>
              )}
              {event.payload_visible === false && (
                <span className="text-faint">({words.payloadHidden})</span>
              )}
              {canRedeliver && blockReason === null && (
                <Button
                  size="sm"
                  variant="ghost"
                  onClick={() =>
                    void change(() =>
                      apiFetch(
                        `/api/duties/${duty}/events/${event.id}/redeliver`,
                        { method: "POST" },
                      ),
                    )
                  }
                >
                  {words.redeliver}
                </Button>
              )}
              {canRedeliver &&
                (blockReason === "chain_too_deep" ||
                  blockReason === "quota_discarded") && (
                  <span className="text-faint">
                    {words.redeliverBlocked[blockReason]}
                  </span>
                )}
            </li>
          );
        })}
      </ul>
      {canLoadOlder && (
        <div>
          <Button
            size="sm"
            variant="ghost"
            disabled={loadingOlder}
            onClick={() => void loadOlder()}
          >
            {words.loadOlder}
          </Button>
        </div>
      )}
    </div>
  );
}

function DutyEditor({
  data,
  thread,
  saved,
  initial,
  busy,
  onCancel,
  onSave,
}: {
  data: State;
  /** The Thread whose Node the Duty works on: its own Thread, or the one it
   *  is registered from. */
  thread: string;
  saved?: TaskModel;
  initial: DutyForm;
  busy: boolean;
  onCancel: () => void;
  onSave: (
    form: DutyForm,
    run: (action: (fields: TaskModelFields) => Promise<void>) => Promise<void>,
  ) => void;
}) {
  const { locale, t, entityName } = useI18n();
  const words = copy[locale];
  const [form, setForm] = useState(initial);
  const [tried, setTried] = useState(false);
  // A Duty always runs its Playbook as written, so one with an Open Seat or an
  // open standing Duty cannot be offered here (contract §3, #1659).
  const dutyPlaybooks = data.registry.filter((entry) => {
    if (String(entry.kind) !== "playbook") return false;
    const doc = editablePlaybook(entry.config);
    return doc !== null && !openSeats(doc).length && !openDuties(doc).length;
  });
  const taskModel = useTaskModel(
    data,
    data.registry.find(
      (e) =>
        form.target === "agent" &&
        e.kind === "agent" &&
        e.id === form.agentId.trim() &&
        e.version === form.agentVersion.trim(),
    ),
    undefined,
    form.target === initial.target &&
      form.agentId === initial.agentId &&
      form.agentVersion === initial.agentVersion
      ? saved
      : undefined,
    // The Conductor runs on the Tenant's model unless the Duty names one.
    form.target === "conductor",
    form.target === "conductor",
  );
  const problems = formProblems(form);
  const set = <K extends keyof DutyForm>(key: K, value: DutyForm[K]) =>
    setForm((current) => ({ ...current, [key]: value }));
  // A Duty's Tasks may work in a named Scratch Space of its Node (#1274).
  const home = useQuery({
    queryKey: ["thread", thread],
    queryFn: () => threadGet(thread),
    enabled: Boolean(thread),
    retry: false,
  });
  const node = home.data?.thread.node;
  const spaces = useQuery({
    queryKey: [
      "scratch-spaces",
      node,
      dashboardContext(),
      transportGeneration(),
    ],
    enabled: Boolean(node),
    queryFn: () => scratchList({ node: node ?? "" }),
  });
  const named = spaces.data?.filter((space) => !space.is_default) ?? [];
  return (
    <form
      className="grid gap-3 rounded-md border border-border p-3"
      onSubmit={(event) => {
        event.preventDefault();
        setTried(true);
        if (!problems.length && taskModel.ready) onSave(form, taskModel.run);
      }}
    >
      <Field label={words.name}>
        <Input
          value={form.title}
          onChange={(event) => set("title", event.target.value)}
        />
      </Field>
      <Field label={words.mission}>
        <Textarea
          value={form.mission}
          onChange={(event) => set("mission", event.target.value)}
        />
      </Field>
      <Field label={words.procedure}>
        <Textarea
          rows={4}
          value={form.procedure}
          onChange={(event) => set("procedure", event.target.value)}
        />
      </Field>
      <Hint>{t("taskGoalCommands")}</Hint>
      <Field label={t("taskGoal")}>
        <Textarea
          rows={3}
          value={form.goal}
          onChange={(event) => set("goal", event.target.value)}
        />
      </Field>
      <Field label={words.target}>
        <NativeSelect
          aria-label={words.target}
          value={form.target}
          onChange={(event) =>
            set("target", event.target.value as DutyForm["target"])
          }
        >
          <option value="agent">{words.targets.agent}</option>
          <option value="playbook">{words.targets.playbook}</option>
          <option value="conductor">{words.targets.conductor}</option>
        </NativeSelect>
      </Field>
      {form.target === "playbook" && (
        <>
          <Field label={t("dutyPlaybook")}>
            <NativeSelect
              aria-label={t("dutyPlaybook")}
              value={form.playbook}
              onChange={(event) => set("playbook", event.target.value)}
            >
              <option value="">{words.choosePlaybook}</option>
              {dutyPlaybooks.map((entry) => (
                <option
                  key={entry.id + "@" + entry.version}
                  value={entry.id + "@" + entry.version}
                >
                  {entityName(entry)} · {entry.version}
                </option>
              ))}
              {form.playbook &&
                !dutyPlaybooks.some(
                  (entry) => entry.id + "@" + entry.version === form.playbook,
                ) && <option value={form.playbook}>{form.playbook}</option>}
            </NativeSelect>
          </Field>
          <Hint>{t("playbookDutyHelp")}</Hint>
        </>
      )}
      {form.target === "conductor" && <Hint>{words.conductorHint}</Hint>}
      {form.target === "agent" && (
        <div className="grid gap-3 sm:grid-cols-2">
          <Field label={words.agentId}>
            <Input
              value={form.agentId}
              onChange={(event) => set("agentId", event.target.value)}
            />
          </Field>
          <Field label={words.agentVersion}>
            <Input
              value={form.agentVersion}
              onChange={(event) => set("agentVersion", event.target.value)}
            />
          </Field>
        </div>
      )}
      {taskModel.fields}
      {taskModel.dialog}
      <Field label={words.timing}>
        <NativeSelect
          value={form.timing}
          onChange={(event) =>
            set("timing", event.target.value as DutyForm["timing"])
          }
        >
          <option value="cron">{words.cron}</option>
          <option value="interval">{words.interval}</option>
          <option value="none">{words.noTiming}</option>
        </NativeSelect>
      </Field>
      {form.timing === "none" ? null : form.timing === "cron" ? (
        <div className="grid gap-3 sm:grid-cols-2">
          <Field label={words.expression}>
            <Input
              className="font-mono"
              value={form.expression}
              onChange={(event) => set("expression", event.target.value)}
            />
          </Field>
          <Field label={words.timeZone}>
            <Input
              value={form.timeZone}
              onChange={(event) => set("timeZone", event.target.value)}
            />
          </Field>
        </div>
      ) : (
        <Field label={words.everyMinutes}>
          <Input
            inputMode="numeric"
            value={form.everyMinutes}
            onChange={(event) => set("everyMinutes", event.target.value)}
          />
        </Field>
      )}
      <Field label={words.pauseAfterFailures}>
        <Input
          inputMode="numeric"
          value={form.pauseAfterFailures}
          onChange={(event) => set("pauseAfterFailures", event.target.value)}
        />
      </Field>
      <div className="grid gap-3 sm:grid-cols-2">
        <Field label={words.mode}>
          <NativeSelect
            value={form.approvalMode}
            onChange={(event) =>
              set(
                "approvalMode",
                event.target.value as DutyForm["approvalMode"],
              )
            }
          >
            <option value="default">{words.defaultMode}</option>
            <option value="manual">Manual</option>
            <option value="auto">Auto</option>
            <option value="dont_ask">Don't ask</option>
            <option value="bypass">Bypass</option>
          </NativeSelect>
        </Field>
        <Field label={words.lateness}>
          <Input
            inputMode="numeric"
            value={form.maxLatenessMinutes}
            onChange={(event) => set("maxLatenessMinutes", event.target.value)}
          />
        </Field>
      </div>
      <Field label={t("scratchSpace")}>
        <NativeSelect
          aria-label={t("scratchSpace")}
          value={form.scratchSpace}
          onChange={(event) => set("scratchSpace", event.target.value)}
        >
          <option value="">{t("scratchNodeDefault")}</option>
          {named.map((space) => (
            <option key={space.id} value={space.id}>
              {space.name} · {space.id.slice(0, 8)}
            </option>
          ))}
          {form.scratchSpace &&
            !named.some((space) => space.id === form.scratchSpace) && (
              <option value={form.scratchSpace}>
                {form.scratchSpace.slice(0, 8)}
              </option>
            )}
        </NativeSelect>
      </Field>
      <ReviewOverride
        value={form.completionReview}
        change={(value) => set("completionReview", value)}
      />
      {spaces.isError && <Alert>{t("scratchLoadError")}</Alert>}
      <Hint>{words.scriptHint}</Hint>
      {form.target === "conductor" && <Hint>{words.conductorScriptHint}</Hint>}
      <ScriptFields
        label={words.router}
        on={form.routerOn}
        language={form.routerLanguage}
        source={form.routerSource}
        tool={form.routerTool}
        onOn={(on) => set("routerOn", on)}
        onLanguage={(language) => set("routerLanguage", language)}
        onSource={(source) => set("routerSource", source)}
        onTool={(tool) => set("routerTool", tool)}
      />
      <ScriptFields
        label={words.watcher}
        on={form.watcherOn}
        language={form.watcherLanguage}
        source={form.watcherSource}
        tool={form.watcherTool}
        onOn={(on) => set("watcherOn", on)}
        onLanguage={(language) => set("watcherLanguage", language)}
        onSource={(source) => set("watcherSource", source)}
        onTool={(tool) => set("watcherTool", tool)}
      >
        {form.watcherCron && (
          <Hint>
            {words.watcherClock}:{" "}
            {clockSummary(form.watcherCron, locale === "ja-JP")}
          </Hint>
        )}
        <Field label={form.watcherCron ? words.watcherGap : words.watcherEvery}>
          <Input
            inputMode="numeric"
            value={form.watcherEveryMinutes}
            onChange={(event) => set("watcherEveryMinutes", event.target.value)}
          />
        </Field>
        <Field label={words.watcherWhileBusy}>
          <NativeSelect
            aria-label={words.watcherWhileBusy}
            value={form.watcherWhileBusy}
            onChange={(event) =>
              set("watcherWhileBusy", event.target.value as "skip" | "all")
            }
          >
            <option value="skip">skip</option>
            <option value="all">all</option>
          </NativeSelect>
        </Field>
      </ScriptFields>
      {((form.routerOn && form.routerLanguage !== "tool") ||
        (form.watcherOn && form.watcherLanguage !== "tool") ||
        form.allowedScriptTools) && (
        <Field label={words.allowedTools}>
          <Textarea
            className="font-mono"
            rows={2}
            spellCheck={false}
            value={form.allowedScriptTools}
            onChange={(event) => set("allowedScriptTools", event.target.value)}
          />
        </Field>
      )}
      {tried && problems.length > 0 && (
        <Alert>
          {problems.map((problem) => words.problems[problem]).join(" / ")}
        </Alert>
      )}
      <div className="flex gap-2">
        <Button type="submit" disabled={busy || !taskModel.ready}>
          {words.save}
        </Button>
        <Button type="button" variant="ghost" onClick={onCancel}>
          {words.cancel}
        </Button>
      </div>
    </form>
  );
}

/** A Router's or Watcher's code, or the Script tool version that takes its
 *  place, in the Duty editor (#1011, #1657). */
function ScriptFields({
  label,
  on,
  language,
  source,
  tool,
  onOn,
  onLanguage,
  onSource,
  onTool,
  children,
}: {
  label: string;
  on: boolean;
  language: ScriptProgram;
  source: string;
  tool: string;
  onOn: (on: boolean) => void;
  onLanguage: (language: ScriptProgram) => void;
  onSource: (source: string) => void;
  onTool: (tool: string) => void;
  children?: ReactNode;
}) {
  const { locale } = useI18n();
  const words = copy[locale];
  return (
    <fieldset className="grid gap-2">
      <label className="flex items-center gap-2 text-sm">
        <input
          type="checkbox"
          checked={on}
          onChange={(event) => onOn(event.target.checked)}
        />
        {label}
      </label>
      {on && (
        <>
          <div className="grid gap-3 sm:grid-cols-2">
            <Field label={words.language}>
              <NativeSelect
                value={language}
                onChange={(event) =>
                  onLanguage(event.target.value as ScriptProgram)
                }
              >
                <option value="python">Python</option>
                <option value="shell">Shell</option>
                <option value="typescript">TypeScript</option>
                <option value="tool">{words.scriptTool}</option>
              </NativeSelect>
            </Field>
            {children}
          </div>
          {language === "tool" ? (
            <Field label={words.toolVersion}>
              <Input
                className="font-mono"
                spellCheck={false}
                value={tool}
                onChange={(event) => onTool(event.target.value)}
              />
            </Field>
          ) : (
            <Field label={words.source}>
              <Textarea
                className="font-mono"
                rows={8}
                spellCheck={false}
                value={source}
                onChange={(event) => onSource(event.target.value)}
              />
            </Field>
          )}
        </>
      )}
    </fieldset>
  );
}
