import type { TaskModel } from "./task-model";
/** Duties (#1011, ADR 0142; from the Schedules of #557): what the API
 *  returns and the pure rules the Duty screens and the notification bell
 *  share. */
import type { NoticeEntry } from "./notifications/model";
import type { TemplateSource } from "./duty-templates-model";

export type ApprovalMode = "manual" | "auto" | "dont_ask" | "bypass";
export type Trigger =
  | { kind: "cron"; expression: string; time_zone: string }
  | { kind: "interval"; every_seconds: number };
export type WhileBusy = "skip" | "all" | "latest_per_key";
export type EventSource =
  | "webhook"
  | "duty_completed"
  | "node_event"
  | "watcher"
  | "topic"
  | "data_change"
  | "delayed"
  /** What a Task handed to the Conductor reached (#1659). */
  | "conductor_result"
  /** What a team that names this Duty reached (#1659, ADR 0266). */
  | "thread_result";
/** A Router's or Watcher's code (#1011): it runs without a model. */
export type ScriptLanguage = "python" | "shell" | "typescript";
export type Script = { language: ScriptLanguage; source: string };
export type Watcher = {
  /** Missing when the Duty's `watcher_tool` names a Script tool. */
  script?: Script | null;
  /** The least time between two runs. */
  every_seconds: number;
  while_busy?: "skip" | "all";
  /** The clock times it runs at; without it, it runs every `every_seconds`. */
  cron?: WatcherCron | null;
};
export type WatcherCron = { expression: string; time_zone: string };
/** What a Router decided about one event. */
export type RouterAction =
  | { action: "drop" }
  | { action: "act" }
  | {
      action: "task";
      title: string;
      description?: string;
      /** Work still open under this key gets the event instead (#1659). */
      key?: string;
      /** Hands the work to the Conductor with this Goal, whatever the Duty's
       *  own target is (#1659). */
      conductor?: { goal: string };
    }
  | { action: "deliver"; task_id: string; input: string };
export type DutyEvent = {
  id: string;
  trigger_id?: string;
  seq?: number;
  source?: EventSource;
  topic?: string | null;
  event_key?: string | null;
  event_id?: string;
  chain_depth?: number;
  redelivered_from?: string | null;
  attempts?: number;
  next_retry_at?: string | null;
  received_at: string;
  payload?: unknown;
  payload_visible?: boolean;
  outcome:
    | "pending"
    | "superseded"
    | "filtered"
    | "started"
    | "delivered"
    | "skipped"
    | "failed"
    | "routing"
    | "dropped"
    | "acted";
  reason: string | null;
  task_id?: string | null;
  router?: RouterAction | null;
};
/** One saved version of a Duty's script, with who saved it and when. */
export type ScriptVersion = {
  id: string;
  duty_id: string;
  role: "router" | "watcher";
  language?: ScriptLanguage;
  source?: string;
  /** The Script tool version it named, in place of code (#1657). */
  tool?: string;
  every_seconds: number | null;
  author: string;
  created_at: string;
};
export type Halt =
  | "paused"
  | "failures"
  | "requester_left"
  | "agent_version_unusable"
  | "playbook_unusable"
  | "thread_deleted"
  | "thread_ended"
  | "scratch_space_unusable"
  | "tenant_deleted";
/** Who carries out a Duty's work: exactly one of the three (#1659). */
export type DutyTarget = {
  agent?: { id: string; version: string } | null;
  /** The Playbook a Duty runs as written (#1497). */
  playbook?: { id: string; version: string } | null;
  /** The Conductor chooses the team that reaches the Duty's Goal. */
  conductor?: boolean;
};
export type Duty = DutyTarget & {
  task_model?: TaskModel | null;
  id: string;
  /** The registration Thread for access and history. Each invocation opens a separate Card. */
  thread_id: string;
  /** The Thread it was registered from; null before #1008. */
  origin_thread_id: string | null;
  requester: string;
  mine: boolean;
  title: string;
  /** What the Duty is for. */
  mission: string;
  /** The checklist its Agent follows on every Task. */
  procedure: string;
  goal?: string | null;
  /** When it wakes by the clock, if it does. */
  trigger: Trigger | null;
  approval_mode: ApprovalMode | null;
  max_lateness_seconds: number;
  /** Failed Tasks in a row after which it pauses itself; 0 never does. */
  pause_after_failures: number;
  /** Decides what each event no Task booked does, instead of one Task per
   *  event (#1011). */
  router?: Script | null;
  /** Polls an outside service on its own interval and reports events. */
  watcher?: Watcher | null;
  /** The exact Script tool versions it names in place of code, as
   *  `id@version` (#1657). */
  router_tool?: string | null;
  watcher_tool?: string | null;
  /** The Script tool versions its inline scripts may call. */
  allowed_script_tools?: string[];
  /** The named Scratch Space its Tasks work in; null for the Node's own
   *  space (#1274). */
  scratch_space_id?: string | null;
  completion_review?: boolean | null;
  watcher_next_at?: string | null;
  /** `ended`: the Thread that created it ended, so it never starts again. */
  status: "active" | "paused" | "stopped" | "ended";
  halt: Halt | null;
  halted_at: string | null;
  halt_reason: string | null;
  successor: string | null;
  next_scheduled_at: string | null;
  consecutive_failures: number;
  created_by_run_id: string | null;
  /** The Marketplace template version it was installed from (#1011 D4). */
  template?: TemplateSource | null;
  revision: number;
  created_at: string;
  updated_at: string;
  /** Its own Thread was deleted; its Requester's next edit or resume
   *  opens a new one, without the old Thread's memory (#991). */
  thread_deleted?: boolean;
  /** Created by a Topology document (a Duty Seat); ends with its Thread and
   *  cannot be chosen as a standing Duty (#1659, ADR 0266). */
  document_seat?: boolean;
  /** What the viewer may do: edit, pause or delete, resume, and take over
   *  as the named successor (#991). */
  may_edit: boolean;
  may_manage: boolean;
  may_resume: boolean;
  may_take_over?: boolean;
};
export type Tick = {
  id: string;
  duty_id: string;
  scheduled_at: string;
  recorded_at: string;
  status: "started" | "completed" | "failed" | "cancelled" | "skipped";
  reason: string | null;
  task_id: string | null;
  started_by: string | null;
  /** Its work was handed to the Conductor (#1659). */
  conductor?: boolean;
};
export type DutyDetail = {
  duty: Duty;
  ticks: Tick[];
  newer_agent_version: string | null;
  /** A later version of its template its Requester may move it to; never
   *  applied by itself (#1011 D4). */
  template_update?: TemplateSource | null;
  /** Saved Router and Watcher versions, newest first. */
  script_versions?: ScriptVersion[];
  /** Pending events currently waiting in durable intake (#1656). */
  waiting_count?: number;
  /** When the oldest currently pending event arrived, if any (#1656). */
  oldest_waiting_at?: string | null;
  may_edit: boolean;
  may_administer: boolean;
};
export type DutyNotice = {
  id: string;
  thread_id: string;
  title: string;
  requester: string;
  halt: Halt;
  halted_at: string | null;
  halt_reason: string | null;
  successor: string | null;
};
export type DutyNotices = {
  stopped: DutyNotice[];
  scheduled_tasks: string[];
};

/** What a person fills in to register or change a Duty. */
export type DutyForm = {
  title: string;
  mission: string;
  procedure: string;
  goal: string;
  /** Who carries the work out; only its own fields are sent. */
  target: "agent" | "playbook" | "conductor";
  agentId: string;
  agentVersion: string;
  /** "none" for a Duty that wakes only on its other triggers. */
  timing: "cron" | "interval" | "none";
  expression: string;
  timeZone: string;
  everyMinutes: string;
  approvalMode: ApprovalMode | "default";
  maxLatenessMinutes: string;
  pauseAfterFailures: string;
  /** The Router, when the Duty has one. */
  routerOn: boolean;
  routerLanguage: ScriptProgram;
  routerSource: string;
  /** The Script tool version, as id@version, when the language is "tool". */
  routerTool: string;
  /** The Watcher, when the Duty has one. */
  watcherOn: boolean;
  watcherLanguage: ScriptProgram;
  watcherSource: string;
  watcherTool: string;
  watcherEveryMinutes: string;
  watcherWhileBusy: "skip" | "all";
  /** The clock times of the Watcher being edited; the form keeps them. */
  watcherCron?: WatcherCron | null;
  /** The Script tool versions inline scripts may call, one per line. */
  allowedScriptTools: string;
  /** A named Scratch Space id; "" for the Node's own space. */
  scratchSpace: string;
  completionReview: boolean | null;
  /** The Playbook the Duty runs as written, as id@version; "" for none. */
  playbook: string;
};
/** What a Router or Watcher runs: code in a language, or a Script tool. */
export type ScriptProgram = ScriptLanguage | "tool";
export type FormProblem =
  | "router"
  | "watcher"
  | "watcher_interval"
  | "script_tool"
  | "title"
  | "mission"
  | "procedure"
  | "agent"
  | "playbook"
  | "goal"
  | "expression"
  | "time_zone"
  | "interval"
  | "lateness"
  | "failures";

export function emptyForm(timeZone: string): DutyForm {
  return {
    title: "",
    mission: "",
    procedure: "",
    goal: "",
    target: "agent",
    agentId: "",
    agentVersion: "",
    timing: "cron",
    expression: "0 9 * * 1-5",
    timeZone,
    everyMinutes: "60",
    approvalMode: "default",
    maxLatenessMinutes: "60",
    pauseAfterFailures: "3",
    routerOn: false,
    routerLanguage: "python",
    routerSource: "",
    routerTool: "",
    watcherOn: false,
    watcherLanguage: "python",
    watcherSource: "",
    watcherTool: "",
    watcherEveryMinutes: "5",
    watcherWhileBusy: "skip",
    allowedScriptTools: "",
    scratchSpace: "",
    completionReview: null,
    playbook: "",
  };
}

export function formOf(duty: Duty): DutyForm {
  return {
    title: duty.title,
    mission: duty.mission,
    procedure: duty.procedure,
    goal: duty.goal ?? "",
    target: duty.conductor ? "conductor" : duty.playbook ? "playbook" : "agent",
    agentId: duty.agent?.id ?? "",
    agentVersion: duty.agent?.version ?? "",
    timing: duty.trigger?.kind ?? "none",
    expression: duty.trigger?.kind === "cron" ? duty.trigger.expression : "",
    timeZone: duty.trigger?.kind === "cron" ? duty.trigger.time_zone : "UTC",
    everyMinutes:
      duty.trigger?.kind === "interval"
        ? String(Math.round(duty.trigger.every_seconds / 60))
        : "60",
    approvalMode: duty.approval_mode ?? "default",
    maxLatenessMinutes: String(Math.round(duty.max_lateness_seconds / 60)),
    pauseAfterFailures: String(duty.pause_after_failures),
    routerOn: Boolean(duty.router || duty.router_tool),
    routerLanguage: duty.router_tool
      ? "tool"
      : (duty.router?.language ?? "python"),
    routerSource: duty.router?.source ?? "",
    routerTool: duty.router_tool ?? "",
    watcherOn: Boolean(duty.watcher),
    watcherLanguage: duty.watcher_tool
      ? "tool"
      : (duty.watcher?.script?.language ?? "python"),
    watcherSource: duty.watcher?.script?.source ?? "",
    watcherTool: duty.watcher_tool ?? "",
    watcherEveryMinutes: duty.watcher
      ? String(Math.round(duty.watcher.every_seconds / 60))
      : "5",
    watcherWhileBusy: duty.watcher?.while_busy === "all" ? "all" : "skip",
    watcherCron: duty.watcher?.cron ?? null,
    allowedScriptTools: (duty.allowed_script_tools ?? []).join("\n"),
    scratchSpace: duty.scratch_space_id ?? "",
    completionReview: duty.completion_review ?? null,
    playbook: duty.playbook
      ? duty.playbook.id + "@" + duty.playbook.version
      : "",
  };
}

/** The largest script source, in bytes, as the server counts it. */
export const MAX_SCRIPT_BYTES = 64 * 1024;

function scriptProblem(source: string): boolean {
  return (
    !source.trim() ||
    source.includes("\0") ||
    new TextEncoder().encode(source).length > MAX_SCRIPT_BYTES
  );
}

/** An exact Script tool version: a range or `latest` names none. */
const SCRIPT_TOOL =
  /^[A-Za-z0-9][A-Za-z0-9._-]*@\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$/;

function allowedTools(form: DutyForm): string[] {
  return form.allowedScriptTools
    .split("\n")
    .map((line) => line.trim())
    .filter(Boolean);
}

/** The Script tool versions the form names, wherever it names them. */
function namedTools(form: DutyForm): string[] {
  return [
    ...(form.routerOn && form.routerLanguage === "tool"
      ? [form.routerTool.trim()]
      : []),
    ...(form.watcherOn && form.watcherLanguage === "tool"
      ? [form.watcherTool.trim()]
      : []),
    ...allowedTools(form),
  ];
}

const CRON_FIELD = /^[\w*,/-]+$/;

/** The fields to fix before sending, checked as far as the browser can; the
 *  server checks the rest. There is no minimum interval (#1012). */
export function formProblems(form: DutyForm): FormProblem[] {
  const problems: FormProblem[] = [];
  if (!form.title.trim() || form.title.trim().length > 200)
    problems.push("title");
  if (!form.mission.trim() || form.mission.length > 16000)
    problems.push("mission");
  if (form.procedure.length > 16000) problems.push("procedure");
  if (
    form.target === "agent" &&
    (!form.agentId.trim() || !form.agentVersion.trim())
  )
    problems.push("agent");
  if (form.target === "playbook" && !form.playbook) problems.push("playbook");
  if (form.target === "conductor" && !form.goal.trim()) problems.push("goal");
  if (form.timing === "cron") {
    const fields = form.expression.trim().split(/\s+/);
    if (fields.length !== 5 || !fields.every((field) => CRON_FIELD.test(field)))
      problems.push("expression");
    if (!form.timeZone.trim()) problems.push("time_zone");
  } else if (form.timing === "interval") {
    const minutes = Number(form.everyMinutes);
    if (!Number.isInteger(minutes) || minutes < 1 || minutes > 366 * 24 * 60)
      problems.push("interval");
  }
  const failures = Number(form.pauseAfterFailures);
  if (!Number.isInteger(failures) || failures < 0 || failures > 1000)
    problems.push("failures");
  const lateness = Number(form.maxLatenessMinutes);
  if (!Number.isInteger(lateness) || lateness < 1 || lateness > 7 * 24 * 60)
    problems.push("lateness");
  if (
    form.routerOn &&
    form.routerLanguage !== "tool" &&
    scriptProblem(form.routerSource)
  )
    problems.push("router");
  if (form.watcherOn) {
    if (form.watcherLanguage !== "tool" && scriptProblem(form.watcherSource))
      problems.push("watcher");
    // A Watcher runs every minute at most often, and at least once a year.
    const minutes = Number(form.watcherEveryMinutes);
    if (!Number.isInteger(minutes) || minutes < 1 || minutes > 366 * 24 * 60)
      problems.push("watcher_interval");
  }
  const allowed = allowedTools(form);
  if (
    !namedTools(form).every((tool) => SCRIPT_TOOL.test(tool)) ||
    new Set(allowed).size !== allowed.length
  )
    problems.push("script_tool");
  return problems;
}

function routerOf(form: DutyForm): Script | undefined {
  return form.routerOn && form.routerLanguage !== "tool"
    ? { language: form.routerLanguage, source: form.routerSource }
    : undefined;
}

/** The Script tool that takes the place of the Router's or Watcher's code. */
function toolOf(form: DutyForm, role: "router" | "watcher") {
  return form[`${role}On`] && form[`${role}Language`] === "tool"
    ? form[`${role}Tool`].trim()
    : undefined;
}

function watcherOf(form: DutyForm): Watcher | undefined {
  return form.watcherOn
    ? {
        ...(form.watcherLanguage === "tool"
          ? {}
          : {
              script: {
                language: form.watcherLanguage,
                source: form.watcherSource,
              },
            }),
        every_seconds: Number(form.watcherEveryMinutes) * 60,
        ...(form.watcherWhileBusy === "skip"
          ? {}
          : { while_busy: form.watcherWhileBusy }),
        ...(form.watcherCron ? { cron: form.watcherCron } : {}),
      }
    : undefined;
}

/** The one target the form names. */
function targetOf(form: DutyForm): DutyTarget {
  switch (form.target) {
    case "agent":
      return {
        agent: { id: form.agentId.trim(), version: form.agentVersion.trim() },
      };
    case "playbook":
      return { playbook: dutyReference(form.playbook) };
    case "conductor":
      return { conductor: true };
  }
}

/** Who carries out a Duty's work, in a few words. */
export function targetLabel(target: DutyTarget): string {
  if (target.conductor) return "Conductor";
  const [name, reference] = target.playbook
    ? ["Playbook", target.playbook]
    : ["Agent", target.agent];
  return reference ? `${name}: ${reference.id}@${reference.version}` : name;
}

/** The body of `POST /api/threads/{thread}/duties`. */
export function definitionOf(form: DutyForm) {
  return {
    title: form.title.trim(),
    mission: form.mission,
    procedure: form.procedure,
    ...(form.goal?.trim() ? { goal: form.goal.trim() } : {}),
    ...targetOf(form),
    ...(timeTrigger(form) ? { trigger: timeTrigger(form) } : {}),
    ...(form.approvalMode === "default"
      ? {}
      : { approval_mode: form.approvalMode }),
    max_lateness_seconds: Number(form.maxLatenessMinutes) * 60,
    pause_after_failures: Number(form.pauseAfterFailures),
    ...(routerOf(form) ? { router: routerOf(form) } : {}),
    ...(watcherOf(form) ? { watcher: watcherOf(form) } : {}),
    ...(form.completionReview == null
      ? {}
      : { completion_review: form.completionReview }),
    ...(toolOf(form, "router") ? { router_tool: toolOf(form, "router") } : {}),
    ...(toolOf(form, "watcher")
      ? { watcher_tool: toolOf(form, "watcher") }
      : {}),
    ...(allowedTools(form).length > 0
      ? { allowed_script_tools: allowedTools(form) }
      : {}),
    ...(form.scratchSpace ? { scratch_space_id: form.scratchSpace } : {}),
  };
}

/** `id@version` as the reference the API takes. */
function dutyReference(value: string) {
  const at = value.lastIndexOf("@");
  return at > 0
    ? { id: value.slice(0, at), version: value.slice(at + 1) }
    : { id: value, version: "" };
}

function timeTrigger(form: DutyForm): Trigger | undefined {
  if (form.timing === "cron")
    return {
      kind: "cron",
      expression: form.expression.trim().replace(/\s+/g, " "),
      time_zone: form.timeZone.trim(),
    };
  if (form.timing === "interval")
    return { kind: "interval", every_seconds: Number(form.everyMinutes) * 60 };
  return undefined;
}

/** The body of `PATCH /api/duties/{id}`: the whole form, with the
 *  Requester's default mode named explicitly. The form counts in whole
 *  minutes; a field left as `original` showed it keeps its exact seconds, so
 *  saving a Duty registered in seconds does not retime it. */
export function patchOf(form: DutyForm, original?: Duty) {
  const definition = definitionOf(form);
  const shown = original ? formOf(original) : undefined;
  const sameInterval =
    original?.trigger?.kind === "interval" &&
    form.timing === "interval" &&
    form.everyMinutes === shown?.everyMinutes;
  const sameLateness = form.maxLatenessMinutes === shown?.maxLatenessMinutes;
  const watcher = watcherOf(form);
  // A Watcher kept in seconds keeps them when its minutes were not touched.
  const sameWatcherInterval =
    watcher &&
    original?.watcher &&
    form.watcherEveryMinutes === shown?.watcherEveryMinutes;
  return {
    title: definition.title,
    mission: definition.mission,
    procedure: definition.procedure,
    ...(form.goal?.trim() === (original?.goal ?? "")
      ? {}
      : { goal: form.goal?.trim() ?? "" }),
    // Naming one target replaces the one the Duty had.
    ...targetOf(form),
    trigger: sameInterval
      ? original.trigger
      : (timeTrigger(form) ?? { kind: "none" as const }),
    pause_after_failures: definition.pause_after_failures,
    max_lateness_seconds:
      sameLateness && original
        ? original.max_lateness_seconds
        : definition.max_lateness_seconds,
    approval_mode: form.approvalMode,
    router: routerOf(form) ?? { kind: "none" as const },
    watcher: watcher
      ? sameWatcherInterval
        ? {
            ...watcher,
            every_seconds:
              original?.watcher?.every_seconds ?? watcher.every_seconds,
          }
        : watcher
      : { kind: "none" as const },
    completion_review: form.completionReview,
    router_tool: toolOf(form, "router") ?? { kind: "none" as const },
    watcher_tool: toolOf(form, "watcher") ?? { kind: "none" as const },
    allowed_script_tools: allowedTools(form),
    scratch_space_id: form.scratchSpace || ("default" as const),
  };
}

/** What became of an event, with the Router's decision when it made one. */
export function eventLabel(event: DutyEvent, ja: boolean): string {
  const outcome = {
    pending: ja ? "待機中" : "pending",
    superseded: ja ? "置換済み" : "superseded",
    filtered: ja ? "除外済み" : "filtered",
    started: ja ? "仕事を開始" : "started a Task",
    delivered: ja ? "仕事に渡した" : "delivered to a Task",
    skipped: ja ? "スキップ" : "skipped",
    failed: ja ? "失敗" : "failed",
    routing: ja ? "ルーターが判断中" : "Router deciding",
    dropped: ja ? "破棄" : "dropped",
    acted: ja ? "ルーターが処理" : "handled by the Router",
  }[event.outcome];
  const router = event.router ? routerLabel(event.router, ja) : "";
  const reason = event.reason ? ` (${event.reason})` : "";
  return `${outcome}${router ? ` · ${router}` : ""}${reason}`;
}

/** A Router's decision in a few words. */
export function routerLabel(action: RouterAction, ja: boolean): string {
  switch (action.action) {
    case "drop":
      return ja ? "ルーター: 破棄" : "Router: drop";
    case "act":
      return ja ? "ルーター: 自分で処理" : "Router: acted";
    // The Task keeps the Duty's title; the Router's title is its note.
    case "task":
      if (action.conductor)
        return ja
          ? `ルーター: Conductor に依頼（${action.title}）`
          : `Router: handed to the Conductor (${action.title})`;
      return ja
        ? `ルーター: 仕事を開始（${action.title}）`
        : `Router: started a Task (${action.title})`;
    case "deliver":
      return ja
        ? `ルーター: 仕事 ${action.task_id} に渡す`
        : `Router: deliver to Task ${action.task_id}`;
  }
}

/** A scheduled time in the viewer's time zone. */
export function formatTime(
  iso: string | null,
  locale: string,
  timeZone?: string,
): string {
  if (!iso) return "—";
  return new Intl.DateTimeFormat(locale, {
    dateStyle: "medium",
    timeStyle: "short",
    ...(timeZone ? { timeZone } : {}),
  }).format(new Date(iso));
}

export function triggerSummary(trigger: Trigger | null, ja: boolean): string {
  if (!trigger) return ja ? "時刻起動なし" : "no time trigger";
  if (trigger.kind === "cron")
    return `${trigger.expression} (${trigger.time_zone})`;
  const minutes = trigger.every_seconds / 60;
  if (minutes % 1440 === 0)
    return ja ? `${minutes / 1440}日ごと` : `every ${minutes / 1440} d`;
  if (minutes % 60 === 0)
    return ja ? `${minutes / 60}時間ごと` : `every ${minutes / 60} h`;
  return ja ? `${minutes}分ごと` : `every ${minutes} min`;
}

const WEEKDAYS = {
  ja: ["日", "月", "火", "水", "木", "金", "土"],
  en: [
    "Sunday",
    "Monday",
    "Tuesday",
    "Wednesday",
    "Thursday",
    "Friday",
    "Saturday",
  ],
};
const WEEKDAY_NAMES = ["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"];

/** Clock times in words when they are hourly, daily, weekly or monthly, else
 *  the cron expression itself. */
export function clockSummary(cron: WatcherCron, ja: boolean): string {
  const fields = cron.expression.trim().split(/\s+/);
  const [minute, hour, day, month, weekday] = fields;
  const number = (text: string, max: number) =>
    /^\d{1,2}$/.test(text) && Number(text) <= max ? Number(text) : undefined;
  const at = number(minute, 59);
  const zone = ` (${cron.time_zone})`;
  if (fields.length !== 5 || at === undefined || month !== "*")
    return cron.expression + zone;
  const two = (value: number) => String(value).padStart(2, "0");
  if (hour === "*" && day === "*" && weekday === "*")
    return (ja ? `毎時${at}分` : `every hour at :${two(at)}`) + zone;
  const atHour = number(hour, 23);
  if (atHour === undefined) return cron.expression + zone;
  const time = `${two(atHour)}:${two(at)}`;
  if (day === "*" && weekday === "*")
    return (ja ? `毎日 ${time}` : `every day at ${time}`) + zone;
  const named = WEEKDAY_NAMES.indexOf(weekday.toUpperCase());
  const dayOfWeek = named >= 0 ? named : number(weekday, 7);
  if (day === "*" && dayOfWeek !== undefined)
    return (
      (ja
        ? `毎週${WEEKDAYS.ja[dayOfWeek % 7]}曜 ${time}`
        : `every ${WEEKDAYS.en[dayOfWeek % 7]} at ${time}`) + zone
    );
  const dayOfMonth = number(day, 31);
  if (dayOfMonth && weekday === "*")
    return (
      (ja
        ? `毎月${dayOfMonth}日 ${time}`
        : `on day ${dayOfMonth} of every month at ${time}`) + zone
    );
  return cron.expression + zone;
}

export const haltCopy: Record<Halt, { ja: string; en: string }> = {
  paused: { ja: "一時停止中", en: "Paused" },
  failures: {
    ja: "続けて失敗したため一時停止しました",
    en: "Paused after failed Tasks in a row",
  },
  requester_left: {
    ja: "依頼者が離れたため停止しました。後継者を待っています",
    en: "Stopped: its Requester left. Waiting for a successor",
  },
  agent_version_unusable: {
    ja: "Agent のバージョンが使えなくなったため停止しました",
    en: "Stopped: its Agent version can no longer be started",
  },
  playbook_unusable: {
    ja: "プレイブックのバージョンが回収されたため停止しました",
    en: "Stopped: its Playbook version was recalled",
  },
  thread_deleted: {
    ja: "職務のスレッドが削除されたため停止しました",
    en: "Stopped: its Thread was deleted",
  },
  thread_ended: {
    ja: "この職務を作ったスレッドが終わったため、終了しました",
    en: "Ended with the Thread that created it",
  },
  scratch_space_unusable: {
    ja: "職務のスクラッチスペースが使えなくなったため停止しました",
    en: "Stopped: its Scratch Space can no longer be used",
  },
  tenant_deleted: {
    ja: "Tenant が削除されたため停止しました",
    en: "Stopped: the Tenant was deleted",
  },
};

/** Said beside a Duty whose own Thread was deleted (#991). */
export const threadDeletedCopy = {
  ja: "職務のスレッドは削除されています。再開すると新しいスレッドが開きます（以前のスレッドの記憶は引き継がれません）。",
  en: "Its Thread was deleted. Resuming it opens a new Thread, without the old Thread's memory.",
};

/** "skipped (limit)" and the like, for the tick history. */
export function tickLabel(tick: Tick, ja: boolean): string {
  const status = {
    started: ja ? "実行中" : "started",
    completed: ja ? "完了" : "completed",
    failed: ja ? "失敗" : "failed",
    cancelled: ja ? "取消" : "cancelled",
    skipped: ja ? "スキップ" : "skipped",
  }[tick.status];
  const reason = tick.reason?.split(":")[0];
  const reasons: Record<string, string> = ja
    ? {
        overlap: "前回が実行中",
        late: "遅すぎた",
        limit: "利用上限",
        interval: "前回から短すぎる",
      }
    : {
        overlap: "overlap",
        late: "late",
        limit: "limit",
        interval: "too soon",
      };
  const shown =
    tick.status === "skipped" && reason
      ? (reasons[reason] ?? tick.reason)
      : tick.reason;
  const manual = tick.started_by
    ? ja
      ? ` · ${tick.started_by} が今すぐ実行`
      : ` · run now by ${tick.started_by}`
    : "";
  return `${status}${shown ? ` (${shown})` : ""}${manual}`;
}

/** Bell entries for stopped Duties (#557 decision 25). They wait in the
 *  pending section until someone resumes or deletes the Duty. */
export function dutyNoticeEntries(
  node: string,
  notices: DutyNotices,
  threadTitle: (id: string) => string,
  ja: boolean,
): { scope: string; entries: NoticeEntry[] } {
  const scope = JSON.stringify([node, "duties"]);
  return {
    scope,
    // Read defensively: a Node without Duties (or a test double) may
    // answer with something other than a DutyNotices object, and a throw
    // here would take the whole dashboard down with the bell.
    entries: (Array.isArray(notices?.stopped) ? notices.stopped : []).map(
      (notice) => ({
        key: JSON.stringify([node, "duty", notice.id]),
        scope,
        signature: `${notice.halt}:${notice.halted_at ?? ""}`,
        kind: "duty_stopped",
        detail:
          `${notice.title} — ${haltText(notice.halt, notice.halt_reason, ja)}`.slice(
            0,
            180,
          ),
        threadTitle: threadTitle(notice.thread_id),
        target: {
          kind: "duty",
          id: notice.id,
          node,
          thread: notice.thread_id,
        },
      }),
    ),
  };
}

/** A Duty-started Task's completion stays in the bell. Its failure still toasts. */
export function quietCompletion(
  kind: NoticeEntry["kind"],
  startedByDuty: unknown,
): boolean {
  return kind === "completed" && typeof startedByDuty === "string";
}

/** Which actions a Duty's row offers the viewer. The server decides
 *  the `may_*` flags from the same rules it enforces: only the Requester
 *  edits or resumes; the Requester or a holder of `duty.administer`
 *  pauses and deletes; only the named successor takes a departed
 *  Requester's Duty over, after which they resume it as its Requester
 *  (#991). "takeOver" makes both calls. */
export function dutyActions(duty: Duty): {
  edit: boolean;
  pause: boolean;
  resume: "resume" | "takeOver" | null;
  remove: boolean;
} {
  return {
    edit: duty.may_edit,
    pause: duty.status === "active" && duty.may_manage,
    resume: duty.may_take_over
      ? "takeOver"
      : duty.status !== "active" && duty.may_resume
        ? "resume"
        : null,
    remove: duty.may_manage,
  };
}

/** Why a Duty stopped, with the server's words when it gave them. */
export function haltText(
  halt: Halt,
  reason: string | null,
  ja: boolean,
): string {
  // The server's refusal text already names the Playbook and the reason.
  if (halt === "playbook_unusable" && reason) return reason;
  const text = haltCopy[halt][ja ? "ja" : "en"];
  return reason ? `${text} (${reason})` : text;
}

export const MAX_EVENT_CHAIN_DEPTH = 8;

export type TriggerKind = "webhook" | "duty_completed" | "node_event" | "topic";

/** Only `topic` triggers accept `latest_per_key`; never coerce non-topic choices silently (#1656). */
export function triggerAllowsWhileBusy(
  kind: TriggerKind,
  whileBusy: WhileBusy,
): boolean {
  return whileBusy !== "latest_per_key" || kind === "topic";
}

/** Elapsed waiting time since `oldestIso` in concise EN/JA units (#1656). */
export function formatWaitingDuration(
  oldestIso: string | null,
  ja: boolean,
  nowMs = Date.now(),
): string {
  if (!oldestIso) return "";
  const ms = Date.parse(oldestIso);
  if (Number.isNaN(ms)) return "";
  const sec = Math.max(0, Math.floor((nowMs - ms) / 1000));
  if (sec < 60) return ja ? `${sec}秒` : `${sec}s`;
  const min = Math.floor(sec / 60);
  if (min < 60) return ja ? `${min}分` : `${min}m`;
  const hrs = Math.floor(min / 60);
  if (hrs < 24) return ja ? `${hrs}時間` : `${hrs}h`;
  const days = Math.floor(hrs / 24);
  return ja ? `${days}日` : `${days}d`;
}

export type RedeliverBlockReason =
  | "in_flight"
  | "chain_too_deep"
  | "quota_discarded";

/** Why an event cannot be redelivered, or null when redelivery is allowed (#1656). */
export function redeliverBlockReason(
  event: DutyEvent,
): RedeliverBlockReason | null {
  if (event.outcome === "pending" || event.outcome === "routing") {
    return "in_flight";
  }
  if ((event.chain_depth ?? 0) > MAX_EVENT_CHAIN_DEPTH) {
    return "chain_too_deep";
  }
  if (
    event.outcome === "skipped" &&
    (event.payload ?? null) === null &&
    (event.reason ?? "").startsWith("STORAGE_QUOTA")
  ) {
    return "quota_discarded";
  }
  return null;
}

/** Combines the refreshed head page with loaded older pages, newest first without duplicates. */
export function mergeEventPages(
  latest: DutyEvent[],
  older: DutyEvent[],
): DutyEvent[] {
  const byId = new Map<string, DutyEvent>();
  for (const event of latest) byId.set(event.id, event);
  for (const event of older) {
    if (!byId.has(event.id)) byId.set(event.id, event);
  }
  return Array.from(byId.values()).sort((a, b) => {
    const sa = a.seq ?? 0;
    const sb = b.seq ?? 0;
    if (sb !== sa) return sb - sa;
    return b.id.localeCompare(a.id);
  });
}

/** Smallest `seq` cursor among loaded events for `before_seq` pagination. */
export function oldestLoadedSeq(events: DutyEvent[]): number | null {
  let min: number | null = null;
  for (const event of events) {
    if (typeof event.seq === "number" && (min === null || event.seq < min)) {
      min = event.seq;
    }
  }
  return min;
}

/** Plan for keeping any already-expanded older event tail contiguous when new events shift the 50-row head page (#1656). */
export function tailRefreshPlan(
  head: DutyEvent[],
  targetFloorSeq: number | null,
): { headTopSeq: number | null; headMinSeq: number | null; needed: boolean } {
  const headTopSeq =
    head.length > 0 && typeof head[0].seq === "number" ? head[0].seq : null;
  const headMinSeq = oldestLoadedSeq(head);
  return {
    headTopSeq,
    headMinSeq,
    needed:
      targetFloorSeq !== null &&
      headMinSeq !== null &&
      headMinSeq > targetFloorSeq,
  };
}

/** Fetches contiguous older event pages from `startCursor` down through `targetFloorSeq`, terminating only at `targetFloorSeq`, page exhaustion, empty page, or non-advancing cursor (#1656). */
export async function fetchContiguousTail(
  startCursor: number,
  targetFloorSeq: number,
  fetchPage: (beforeSeq: number) => Promise<DutyEvent[]>,
  pageSize = 50,
): Promise<DutyEvent[]> {
  const collected: DutyEvent[] = [];
  let cursor: number | null = startCursor;
  while (cursor !== null && cursor > targetFloorSeq) {
    const page = await fetchPage(cursor);
    if (page.length === 0) break;
    collected.push(...page);
    const pageMin = oldestLoadedSeq(page);
    if (pageMin === null || pageMin >= cursor) {
      throw new Error("Event history pagination cursor did not advance");
    }
    if (page.length < pageSize || pageMin <= targetFloorSeq) {
      break;
    }
    cursor = pageMin;
  }
  return collected;
}
