/**
 * Wording of the Reports app (#1868) in English and Japanese.
 *
 * Domain terms the dashboard keeps in English in Japanese text (KGI, KPI,
 * Duty, Node, Task, Budget, Soft Limit, Hard Limit, Tenant) stay so here.
 */

import type {
  CertificationReason,
  LimitWarning,
  RecordProblem,
} from "./logic.ts";

export type Lang = "en" | "ja";

export function langOf(locale: string | null | undefined): Lang {
  return (locale ?? "").toLowerCase().startsWith("ja") ? "ja" : "en";
}

/** Numbers with digit grouping and at most two decimals. */
export function formatCount(
  value: number | null | undefined,
  locale: string,
): string {
  if (value === null || value === undefined || !Number.isFinite(value)) {
    return "—";
  }
  try {
    return new Intl.NumberFormat(locale || "en", {
      maximumFractionDigits: 2,
    }).format(value);
  } catch {
    return String(value);
  }
}

const en = {
  lang: "en" as Lang,
  title: "Reports",
  // Header
  builtAt: (at: string) => `Built ${at}`,
  changesSince: (at: string) => `changes since ${at}`,
  firstReport: "no earlier Report to compare with",
  refresh: "Refresh",
  loading: "Building your Report…",
  updated: "Report updated.",
  failedTitle: "The Report could not be built",
  failedBody: "Try again; if it keeps failing, tell an administrator.",
  retry: "Try again",
  cannotShow: "This could not be opened",
  notify: "Notifications",
  manage: "Manage",
  newKgi: "New KGI",
  newKpi: "New KPI",
  recordValue: "Enter a value by hand",
  // Glance strip
  glanceLabel: "At a glance",
  glanceWaiting: "Waiting for you",
  glanceWaitingNone: "Nothing is waiting",
  glanceLongest: (d: string) => `longest wait ${d}`,
  glanceKgi: "KGIs off course",
  glanceKgiOf: (n: number) => `of ${n} KGI${n === 1 ? "" : "s"}`,
  glanceKgiAllOk: (n: number) =>
    `all ${n} KGI${n === 1 ? " is" : "s are"} on course`,
  glanceKgiNone: "No KGI yet",
  glanceStopped: "Stopped or failed",
  glanceStoppedNone: "Nothing has stopped",
  // Sections
  secPending: "Waiting for you",
  secKgis: "KGIs",
  secCertified: "Certified KPIs",
  secStopped: "Stopped or failed work",
  secDutyTasks: "Finished Tasks by Duty",
  secGoals: "Goal judgments",
  secSpend: "Spend against Budget",
  secUncertified: "Uncertified KPIs",
  secNoKgi: "Duties serving no KGI",
  none: "None",
  showMore: (n: number) => `Show ${n} more`,
  // Pending
  pendingEmpty: "Nothing is waiting for you.",
  waiting: (d: string) => `waiting ${d}`,
  waitingUnknown: "waiting for an unknown time",
  openCard: "Open Card",
  openDuty: "Open Duty",
  openRequest: "Open request",
  viewHistory: "View history",
  viewKgi: "View KGI",
  decisionKinds: {
    tool_approval: "Approval",
    approval: "Approval",
    question: "Question",
    catalog_approval: "Catalog Approval Request",
    kgi_takeover: "KGI takeover",
  } as Record<string, string>,
  decisionOther: "Needs you",
  tenantWide: "Tenant",
  node: (n: string) => `Node: ${n}`,
  // KGI
  kgiEmpty: "No KGI has been set yet.",
  kgiEmptyHint:
    "A KGI is a business result with a target. Aidash measures it and shows here whether it is on course.",
  kgiEmptyNoRight:
    "KGIs are set by a Node's administrators or by Tenant Administrators.",
  createFirstKgi: "Set the first KGI",
  tenantKgi: "Tenant KGI",
  target: (v: string) => `target ${v}`,
  ceiling: (v: string) => `target ${v} or less`,
  expectedToday: (v: string) => `expected by today ${v}`,
  onTrack: "On course",
  behindPace: (pct: string) => `Behind pace${pct}`,
  overPace: (pct: string) => `Over pace${pct}`,
  overTarget: (pct: string) => `Over target${pct}`,
  belowTarget: (pct: string) => `Below target${pct}`,
  paceNone: {
    no_value: "No value measured yet",
    no_deadline: "No deadline, so no pace",
    invalid_period: "Period cannot be read",
    ended: "Ended",
    awaiting_takeover: "Awaiting takeover",
  } as Record<string, string>,
  paceNa: "No pace",
  ended: "Ended",
  awaitingTakeover: "awaiting takeover",
  measurementStopped: "Measurement has stopped until someone takes it over.",
  takenOverBy: (name: string) => `taken over by ${name}`,
  takeOver: "Take over",
  certified: "certified",
  certifiedVia: (v: string) => `certified (Marketplace ${v})`,
  uncertified: "uncertified",
  uncertifiedProposed: "uncertified (agent-proposed)",
  lapsed: "certification lapsed",
  certifierLeft: "certifier left (kept)",
  selfReported: "self-reported",
  selfReportedHint: "A model wrote this number. It never feeds a KGI.",
  kgiEnded: "KGI ended",
  modelExcluded: (n: number) =>
    `${n} model value${n === 1 ? "" : "s"} excluded`,
  toolExcluded: (n: number) =>
    `${n} value${n === 1 ? "" : "s"} from other Script tools excluded`,
  failedNote: (at: string, error: string, value: string, goodAt: string) =>
    `Measurement failed at ${at}: ${error}. Last good: ${value} (${goodAt}).`,
  showingLastGood: "Showing the last good value.",
  sincePrev: (d: string) => `${d} since the last Report`,
  noChange: "no change since the last Report",
  periods: {
    week: "this week",
    month: "this month",
    quarter: "this quarter",
    cumulative: "cumulative",
  } as Record<string, string>,
  aggregations: {
    sum: "total",
    count: "count",
    latest: "latest value",
    average: "average",
  } as Record<string, string>,
  due: (at: string) => `due ${at}`,
  actionsFor: (name: string) => `Actions for ${name}`,
  edit: "Edit",
  measurementDuty: "Set up its measurement Duty",
  certify: "Certify",
  certifyAgain: "Certify again",
  certifyHint:
    "A label that says this measures what it claims. It blocks nothing.",
  endKgi: "End KGI…",
  endKgiConfirm:
    "An ended KGI is never deleted or reopened, and its KPIs lose their KGI.",
  endKgiDo: "End this KGI",
  endedNote: "Ended KGIs are never deleted or reopened.",
  proposedTitle: "Proposed KGIs",
  proposedHint:
    "(written by non-administrators; count for nothing in totals or pace checks):",
  proposed: "proposed",
  // KPI
  certifiedEmpty: "No certified KPIs in view.",
  uncertifiedEmpty: "No uncertified or lapsed KPIs.",
  servesKgi: (n: string) => `KGI: ${n}`,
  ofDuty: (n: string) => `Duty: ${n}`,
  // Stopped
  stoppedEmpty:
    "No stopped Duties, stuck Tasks, Hard Limits, or failed measurements.",
  stoppedKinds: {
    stuck_task: "Stuck Task",
    stopped_duty: "Stopped Duty",
    failed_measurement: "Failed measurement",
    hard_limit: "Hard Limit reached",
  } as Record<string, string>,
  stuckReason: "stuck on the Kanban",
  dutyStops: {
    requester_left: "Its requester has left.",
    hard_limit: "It reached its Hard Limit.",
    repeated_trigger_failure: "Its time trigger kept failing.",
  } as Record<string, string>,
  dutyStopNext: {
    requester_left:
      "Its named successor, or an administrator, restarts it under Settings › Duties.",
    hard_limit:
      "Raise the Budget or wait for the next window, then enable it under Settings › Duties.",
    repeated_trigger_failure:
      "Check its trigger and enable it again under Settings › Duties.",
  } as Record<string, string>,
  lastGood: (value: string, at: string) => `last good ${value} (${at})`,
  viewIndicator: "View the indicator",
  // Duty tasks
  dutyTasksEmpty: "No Duties in view.",
  colDuty: "Duty",
  colNode: "Node",
  colFinished: "Finished",
  colChange: "Change",
  finishedTotal: (n: string) => `${n} finished`,
  // Goals
  goalsEmpty: "No Goal judgments recorded in view.",
  goalMet: "met",
  goalNotYet: "not yet met",
  goalImpossible: "impossible",
  goalMetList: (n: number) => `${n} met`,
  // Spend
  spendSince: (at: string) => `since ${at}`,
  unpriced: (n: number) =>
    `${n} model calls have no price and are not in this total.`,
  budgetsEmpty: "No Budget standings in view.",
  colScope: "Scope",
  colBudget: "Budget",
  colWindow: "Window",
  colSpent: "Spent",
  colUse: "Use",
  colStatus: "Status",
  budgetScopes: {
    tenant: "tenant",
    node: "node",
    duty: "duty",
    self: "self",
  } as Record<string, string>,
  budgetWindows: {} as Record<string, string>,
  softAt: (v: string) => `Soft Limit ${v}`,
  hardAt: (v: string) => `Hard Limit ${v}`,
  noLimit: "no limit",
  budgetOk: "ok",
  budgetSoft: "Soft Limit",
  budgetHard: "Hard Limit",
  topDuties: "Top 5 Duties",
  colSpend: "Spend",
  topDutiesEmpty: "No Duty spend data recorded.",
  // Duties without KGI
  noKgiEmpty: "Every visible Duty serves an active KGI.",
  noKgiReasons: {
    no_kpi: "no KPI declared",
    kgi_ended: "linked KGI ended — relink needed",
    kgi_proposed_or_missing: "linked KGI is proposed or outside view",
  } as Record<string, string>,
  declareKpi: "Declare a KPI",
  // About
  about: "About this Report",
  aboutNoModel:
    "Built without a model, from the records you may read, when you open it.",
  aboutTz: (tz: string) => `Times are shown in ${tz}.`,
  aboutRetention: (months: number) =>
    `Measured values are kept for ${months} month${months === 1 ? "" : "s"}.`,
  aboutChange: "Changes are counted from the last time you opened Reports.",
  // Banners
  leftOut: "Left out of this Report: ",
  andMore: (n: number) => ` and ${n} more`,
  setupTitle: "Start using Reports",
  setupStep1: "Prepare where Reports keeps its numbers",
  setupStep1Hint: "Once for each Node. Nothing else in the Node changes.",
  setupNode: (n: string) => `Prepare ${n}`,
  setupDone: "ready",
  setupStep2: "Set the first KGI",
  setupStep2Hint: "A result you care about, with a target.",
  setupStep3: "Be told when something changes",
  setupStep3Hint: "Your bell rings only when what you follow has changed.",
  notSetUp: (n: string) => `Reports is not set up in ${n}.`,
  askAdmin: " Ask an administrator of the Node to set it up.",
  setUp: "Set up",
  foreign: (node: string, kind: string, id: string) =>
    `${node} has a Collection named "${kind}" that is not Reports' own (${id}). Reports neither reads nor changes it.`,
  adopt: "Use it for Reports",
  adoptConfirm: "Let Reports use this Collection?",
  adoptConfirmMeasurement:
    " Reports will set its retention and expire old measurements in it.",
  retentionDrift: (s: string) =>
    `Measurement retention differs from Placement settings on: ${s}.`,
  retentionApply: (d: number) => `Apply retention (${d} d)`,
  unset: "unset",
  // Drawers
  close: "Close",
  cancel: "Cancel",
  kgiCreateTitle: "New KGI",
  kgiEditTitle: (n: string) => `Edit KGI: ${n}`,
  kpiCreateTitle: "New KPI",
  kpiEditTitle: (n: string) => `Edit KPI: ${n}`,
  measurementTitle: "Enter a value by hand",
  followTitle: "Notifications",
  followEditTitle: (n: string) => `Edit follow: ${n}`,
  kgiNoRight:
    "KGIs are set by a Node's administrators, or by Tenant Administrators.",
  grpWhat: "What to reach",
  grpHow: "How it is counted",
  grpMeasure: "How it is measured",
  grpAdvanced: "More settings",
  fName: "Name",
  fNamePh: "e.g. Shipped PRs",
  fScope: "Whose KGI",
  scopeNode: "Node KGI",
  scopeTenant: (n: string) => `Tenant KGI (default Node: ${n})`,
  fNode: "Node",
  fUnit: "Unit",
  fUnitPh: "e.g. PRs, USD, hours",
  fDirection: "Which way is better",
  dirHigher: "Higher is better",
  dirLower: "Lower is better",
  fTarget: "Target",
  fPeriod: "Period",
  periodOpts: {
    week: "Week",
    month: "Month",
    quarter: "Quarter",
    cumulative: "Cumulative",
  } as Record<string, string>,
  fAggregation: "Aggregation",
  aggOpts: {
    sum: "Sum",
    count: "Count",
    latest: "Latest",
    average: "Average",
  } as Record<string, string>,
  fDeadline: "Deadline (optional, ISO-8601)",
  fDeadlineHint: "Only for a cumulative KGI. Without one, pace is not judged.",
  fMethod: "Measurement method",
  methods: {
    certified_script: "Certified Script tool",
    marketplace_measurement: "Marketplace measurement",
    aidash_records: "Aidash records",
    manual_entry: "Manual entry",
    self_reported: "Self-reported (model)",
  } as Record<string, string>,
  fScript: "Script tool (id@version)",
  fMarketplace: "Marketplace measurement (id@version)",
  fTimeZone: "Time zone",
  fPace: "Pace threshold ratio",
  fPaceHint: "0.2 tells followers when it is 20% or more off pace.",
  fSuccessor: "Named successor ID (optional)",
  fSuccessorEdit: "Named successor ID",
  successorHint: "Takes the KGI over if you leave.",
  successorNone: "(none)",
  limitsHint: (count: number, limit: number, nodeLimit: number) =>
    `Tenant KGIs: ${count}/${limit} · Node limit: ${nodeLimit}`,
  tenantOutside:
    "Tenant KGIs live in the Tenant's default Node, which is outside this view.",
  createKgi: "Create KGI",
  saveChanges: "Save changes",
  kgiEditHint:
    "A change to how the KGI is measured lapses its Certification for good.",
  carryOver:
    "Keep the Certification across this Marketplace version change (Version Carry-over)",
  kpiCreateHint: (limit: number) =>
    `Duty KPI limit: ${limit} per Duty. The KPI lives in its Duty's Node and serves a KGI of that Node or a Tenant KGI. New KPIs appear uncertified until certified by a Node or Tenant Administrator.`,
  fDuty: "Duty",
  fServedKgi: "Served KGI",
  createKpi: "Create KPI",
  kpiEditHint:
    "Target-only edits preserve Certification. Changing unit, direction, period, aggregation, served KGI, or measurement method lapses Certification for good.",
  currentKgiGone: "Current KGI (ended or out of view)",
  saveKpi: "Save KPI",
  fIndicator: "Indicator",
  indicatorEntry: (kind: string, name: string, unit: string, node: string) =>
    `${kind}: ${name} in ${unit} (${node})`,
  fValue: "Value, in the indicator's unit",
  writeMeasurement: "Write measurement",
  manualHint:
    "Your name is recorded with the value. A value a person enters counts for a KGI.",
  followHint: (node: string) =>
    `A follow is kept in the Tenant's default Node (${node}). Its Report Duty rings only your bell, and uses no model. It tells of another Node once a Tenant Administrator approves that Node for Reports under Settings > Apps.`,
  followYours: "Your notifications",
  followNew: "Add a notification",
  followScopeAll: "everything followed",
  followUnreadable:
    "Its choices can no longer be read. Edit it to choose again.",
  followCounts: (nodes: number, duties: number, kgis: number) =>
    [
      [nodes, "Nodes"],
      [duties, "Duties"],
      [kgis, "KGIs"],
    ]
      .filter(([count]) => (count as number) > 0)
      .map(([count, noun]) => `${count} ${noun}`)
      .join(", "),
  everyCompletion: "every completion",
  everyMinutes: (n: number) => `every ${n} min`,
  reportDuty: (n: string) => `Report Duty: ${n}`,
  noReportDuty: "no Report Duty yet",
  createReportDuty: "Create Report Duty",
  followEnd: "End",
  fFollowName: "Name",
  followDefaultName: "My Report",
  fFollowScope: "Scope",
  followAll: "Everything followed",
  followSelected: "Only what is selected below",
  followAllHint:
    "Tenant KGIs, the KGIs of Nodes you administer and the Duties you request.",
  fNodes: "Nodes",
  fDuties: "Duties",
  fKgis: "KGIs",
  fBatch: (min: number, max: number) =>
    `Gather Duty completions for (minutes, ${min}–${max})`,
  fEveryTime: "Tell me on every Duty completion instead",
  followPaceHint:
    "Followed KGIs are also checked once a day; you are told when one is off pace.",
  saveFollow: "Save follow",
  addFollow: "Add follow",
  tooManyDuties: (n: number, max: number) =>
    `This follow covers ${n} Duties; one Report Duty can listen to ${max}. Select fewer.`,
  // Reasons the rules give
  recordProblem: (p: RecordProblem): string => {
    switch (p.code) {
      case "missing":
        return `${p.field} is missing`;
      case "unknown":
        return `${p.field} is not known`;
      case "not_number":
        return `${p.field} is not a number`;
      case "not_time":
        return `${p.field} is not a time`;
      case "not_text":
        return `${p.field} is not text`;
      case "duty_outside_node":
        return `"${p.name}" names a Duty that is not in this Node`;
    }
  },
  certifiedParts: {
    unit: "unit",
    direction: "direction",
    period: "period",
    aggregation: "aggregation",
    kgiId: "served KGI",
    measurementMethod: "measurement method",
    scriptToolVersion: "script version",
    marketplaceVersion: "marketplace version",
  } as Record<string, string>,
  certificationReason: (r: CertificationReason): string => {
    const parts = (fields: string[]) =>
      fields.map((f) => en.certifiedParts[f] ?? f).join(", ");
    switch (r.code) {
      case "authority_unknown":
        return "a Certification exists, but its writer's authority cannot be shown";
      case "history_gone":
        return `version ${r.version} is no longer in the kept history`;
      case "changed":
        return [
          r.meaning.length > 0 ? `meaning changed (${parts(r.meaning)})` : "",
          r.measurement.length > 0
            ? `measurement changed (${parts(r.measurement)})`
            : "",
        ]
          .filter(Boolean)
          .join("; ");
      case "no_marketplace_version":
        return "no Marketplace version is chosen";
      case "marketplace_not_measured":
        return `${r.pin} has not written a measurement yet`;
    }
  },
  limitWarning: (w: LimitWarning): string => {
    const what =
      w.scope === "tenant_kgi"
        ? "Tenant KGIs"
        : w.scope === "node_kgi"
          ? `KGIs of Node ${w.name}`
          : `KPIs of Duty ${w.name}`;
    return `${what}: ${w.currentCount}, over the limit of ${w.limit}. Nothing is removed.`;
  },
  measurementFailed: "measurement failed",
  spentOf: (amount: string, limit: string | null, currency: string) =>
    `Spent ${amount}${limit === null ? "" : ` / ${limit}`} ${currency}`,
  // Refusals
  fieldRequired: (label: string) => `${label} is required.`,
  fieldNumber: (label: string) => `${label} must be a valid number.`,
  fieldUnknown: (label: string) => `${label} is not known.`,
  paceRange: "Pace threshold must be above 0 and at most 1.",
  badTimeZone: (v: string) => `"${v}" is not a time zone.`,
  badDeadline: "Deadline must be an ISO-8601 time.",
  badSuccessor: (id: string) =>
    `Successor "${id}" is not a member in your view.`,
  changedSince: (version: number) =>
    `This changed since you opened it (now v${version}). Look at it again.`,
  formUnreadable: "The form could not be read.",
  nodeOutside: "Node is outside your readable view.",
  collectionMissing: (node: string, kind: string) =>
    `Reports is not set up in ${node}: it has no ${kind} Collection of its own there. An administrator of the Node can set it up.`,
  scriptPin: (pin: string) => `"${pin}" must name a Script tool as id@version.`,
  scriptNotFound: (pin: string, node: string) =>
    `Script tool "${pin}" was not found in ${node}.`,
  modelNeverKgi: "A number a model wrote never counts for a KGI.",
  fScopeHint:
    "The Task count of the whole Tenant also needs a Tenant Administrator's approval of every Node under Settings > Apps.",
  throughputNeedsAll:
    "Only someone who can read every Thread in every Node can set the throughput of the whole Tenant. Choose another measurement, or ask such a person.",
  marketplacePin: "Name the Marketplace measurement as id@version.",
  notMarketplace: (pin: string) =>
    `"${pin}" comes with an app; it is not a Marketplace measurement.`,
  limitReached: (limit: number, count: number) =>
    `The limit of ${limit} is reached (${count} active). End one first, or ask a Tenant Administrator to raise the limit.`,
  setupForbidden: (node: string) =>
    `Only administrators of ${node} may set Reports up there.`,
  adoptForbidden: (node: string) =>
    `Only administrators of ${node} may give Reports a Collection there.`,
  adoptGone: "That Collection is no longer waiting to be adopted.",
  retentionForbidden:
    "Only Tenant Administrators or Node Administrators may update measurement retention.",
  tenantKgiForbidden: "Only Tenant Administrators may set Tenant KGIs.",
  nodeKgiForbidden: (node: string) =>
    `Only administrators of ${node} may set its Node KGIs.`,
  kgiNotFound: "KGI not found.",
  kpiNotFound: "KPI not found.",
  followNotFound: "Follow not found.",
  kgiForbidden: {
    edit: "Not authorized to edit this KGI.",
    end: "Not authorized to end this KGI.",
    takeOver: "Not authorized to take over this KGI.",
    certify: "Not authorized to certify this KGI.",
  },
  kgiIsEnded: "Ended KGIs cannot be edited or reopened.",
  notAwaitingTakeover: "This KGI is not waiting for anyone to take it over.",
  kgiNotServable: (node: string) =>
    `A KPI in ${node} serves an active KGI of that Node, or a Tenant KGI.`,
  dutyOutside: "That Duty is outside your view.",
  kpiCertifyForbidden:
    "Only Tenant Administrators or the Duty's Node Administrators may certify KPIs.",
  indicatorUnknown: "Select an indicator in your view that has not ended.",
  followOutside:
    "Report Duties live in the Tenant's default Node, which is outside this view.",
  followNotSetUp: (node: string) =>
    `Reports is not set up in ${node} yet. An administrator of that Node can set it up.`,
  followNoPage: "This Placement has no page a notice could open.",
  selectionOutside: "The selection names something outside your view.",
  selectionEmpty: "Select at least one Node, Duty or KGI to follow.",
  batchRange: (min: number, max: number) =>
    `Batch interval must be ${min} to ${max} whole minutes.`,
  nameTooLong: (max: number) => `Name must be at most ${max} characters.`,
  notFound: "Not found.",
  noSession: "Missing viewer session token.",
  methodNotAllowed: "Method not allowed.",
  apiRefused: (_code: string, message: string) => message,
  fCollection: "Collection",
  fKind: "Kind",
  fBatchInterval: "Batch interval",
  fKgiName: "KGI name",
  fKpiName: "KPI name",
  fNumber: "Value",
  fPaceShort: "Pace threshold",
  fDirectionShort: "Direction",
  // What was done
  didSetUp: (node: string) => `Reports is set up in ${node}.`,
  didAdopt: (kind: string, node: string) =>
    `Reports now uses the ${kind} Collection of ${node}.`,
  didRetention: (days: number, nodes: string[], expired: number) =>
    `${
      nodes.length > 0
        ? `Updated measurement retention to ${days} days on: ${nodes.join(", ")}.`
        : `Measurement retention is already ${days} days on every Node you administer.`
    }${expired > 0 ? ` ${expired} older measurements expired.` : ""}`,
  didCreateKgi: (name: string) => `Created KGI "${name}".`,
  didUpdateKgi: (name: string) => `Updated KGI "${name}".`,
  didEndKgi: (name: string) =>
    `Ended KGI "${name}". Linked KPIs now show "KGI ended".`,
  didTakeOver: (name: string) => `Took over KGI "${name}".`,
  didCertifyKgi: (name: string, version: number) =>
    `Certified KGI "${name}" measurement at v${version}.`,
  didCreateKpi: (name: string) =>
    `Created KPI "${name}" (uncertified until reviewed).`,
  didUpdateKpi: (name: string) => `Updated KPI "${name}".`,
  didCertifyKpi: (name: string, version: number) =>
    `Certified KPI "${name}" at v${version}.`,
  didMeasure: (value: string, unit: string, name: string) =>
    `Recorded manual measurement (${value} ${unit}) for "${name}".`,
  didAddFollow: (name: string) =>
    `Added the follow "${name}". Confirm its Report Duty to be told of changes.`,
  didSaveFollow: (name: string) => `Saved the follow "${name}".`,
  dutyKeepsOwn: (name: string, interval: boolean) =>
    `The Report Duty "${name}" keeps the Duties it listens to${interval ? " and how it gathers them" : ""}. If you changed those, edit the Duty too.`,
  didEndFollow: (name: string) =>
    `Ended the follow "${name}". Its Report Duty tells you nothing more.`,
  // The bell
  noticeTitle: (name: string, total: number) =>
    `${name}: ${total} ${total === 1 ? "change" : "changes"}`,
  noticeUntoldTitle: (name: string) => `${name}: changed`,
  noticeUntold:
    "Something changed at an earlier check. Open the Report to see it.",
  noticeMore: (n: number) => `and ${n} more`,
  noticePace: (name: string, pct: number, over: boolean, target: boolean) =>
    target
      ? `${name} is ${over ? "over" : "below"} target by ${pct}%`
      : `${name} is ${over ? "over" : "behind"} pace by ${pct}%`,
  noticeWaiting: (what: string) => `Waiting for you: ${what}`,
  noticeFinished: (duty: string, count: number) =>
    `${duty}: ${count} finished Tasks`,
};

export type Messages = typeof en;

const ja: Messages = {
  lang: "ja",
  title: "レポート",
  builtAt: (at) => `${at} 時点`,
  changesSince: (at) => `${at} からの変化を表示`,
  firstReport: "初回のため、比較できる前回のレポートはありません",
  refresh: "更新",
  loading: "レポートを作成しています…",
  updated: "レポートを更新しました。",
  failedTitle: "レポートを作成できませんでした",
  failedBody: "もう一度お試しください。続く場合は管理者に知らせてください。",
  retry: "もう一度試す",
  cannotShow: "開けませんでした",
  notify: "通知設定",
  manage: "管理",
  newKgi: "KGI を追加",
  newKpi: "KPI を追加",
  recordValue: "値を手入力",
  glanceLabel: "現在の状況",
  glanceWaiting: "あなたの対応待ち",
  glanceWaitingNone: "対応待ちはありません",
  glanceLongest: (d) => `最長 ${d} 待ち`,
  glanceKgi: "要注意の KGI",
  glanceKgiOf: (n) => `KGI ${n} 件中`,
  glanceKgiAllOk: (n) => `KGI ${n} 件すべて順調`,
  glanceKgiNone: "KGI は未設定",
  glanceStopped: "停止・失敗",
  glanceStoppedNone: "停止した作業はありません",
  secPending: "あなたの対応待ち",
  secKgis: "KGI",
  secCertified: "認定済みの KPI",
  secStopped: "停止・失敗した作業",
  secDutyTasks: "Duty ごとの完了 Task",
  secGoals: "ゴール判定",
  secSpend: "支出と Budget",
  secUncertified: "未認定の KPI",
  secNoKgi: "KGI に紐づかない Duty",
  none: "なし",
  showMore: (n) => `ほか ${n} 件を表示`,
  pendingEmpty: "いま、あなたの対応を待っているものはありません。",
  waiting: (d) => `${d} 待ち`,
  waitingUnknown: "待ち時間は不明",
  openCard: "カードを開く",
  openDuty: "Duty を開く",
  openRequest: "リクエストを開く",
  viewHistory: "履歴を見る",
  viewKgi: "KGI を見る",
  decisionKinds: {
    tool_approval: "承認",
    approval: "承認",
    question: "質問",
    catalog_approval: "カタログ承認リクエスト",
    kgi_takeover: "KGI の引き継ぎ",
  },
  decisionOther: "対応待ち",
  tenantWide: "Tenant 全体",
  node: (n) => `Node: ${n}`,
  kgiEmpty: "KGI はまだ設定されていません。",
  kgiEmptyHint:
    "KGI は、目標値のある事業上の成果です。Aidash が測定し、順調かどうかをここに表示します。",
  kgiEmptyNoRight:
    "KGI は Node の管理者または Tenant Administrator が設定します。",
  createFirstKgi: "最初の KGI を設定",
  tenantKgi: "Tenant KGI",
  target: (v) => `目標 ${v}`,
  ceiling: (v) => `目標 ${v} 以下`,
  expectedToday: (v) => `今日時点の目安 ${v}`,
  onTrack: "順調",
  behindPace: (pct) => `ペース遅れ${pct}`,
  overPace: (pct) => `ペース超過${pct}`,
  overTarget: (pct) => `目標を超過${pct}`,
  belowTarget: (pct) => `目標に未達${pct}`,
  paceNone: {
    no_value: "測定値がまだありません",
    no_deadline: "期限がないためペース判定なし",
    invalid_period: "期間を読み取れません",
    ended: "終了",
    awaiting_takeover: "引き継ぎ待ち",
  },
  paceNa: "ペース判定なし",
  ended: "終了",
  awaitingTakeover: "引き継ぎ待ち",
  measurementStopped: "引き継がれるまで測定は止まっています。",
  takenOverBy: (name) => `${name} が引き継ぎ済み`,
  takeOver: "引き継ぐ",
  certified: "認定済み",
  certifiedVia: (v) => `認定済み（Marketplace ${v}）`,
  uncertified: "未認定",
  uncertifiedProposed: "未認定（エージェントの提案）",
  lapsed: "認定が失効",
  certifierLeft: "認定者は離任（認定は有効）",
  selfReported: "自己申告",
  selfReportedHint: "モデルが書いた数値です。KGI には反映されません。",
  kgiEnded: "KGI は終了",
  modelExcluded: (n) => `モデルが書いた値 ${n} 件を除外`,
  toolExcluded: (n) => `別の Script tool の値 ${n} 件を除外`,
  failedNote: (at, error, value, goodAt) =>
    `${at} の測定に失敗しました（${error}）。最後の正常値: ${value}（${goodAt}）。`,
  showingLastGood: "最後の正常値を表示しています。",
  sincePrev: (d) => `前回から ${d}`,
  noChange: "前回から変化なし",
  periods: {
    week: "今週",
    month: "今月",
    quarter: "今四半期",
    cumulative: "累計",
  },
  aggregations: {
    sum: "合計",
    count: "件数",
    latest: "最新値",
    average: "平均",
  },
  due: (at) => `期限 ${at}`,
  actionsFor: (name) => `${name} の操作`,
  edit: "編集",
  measurementDuty: "測定 Duty を設定",
  certify: "認定する",
  certifyAgain: "再認定する",
  certifyHint:
    "「この指標は意図どおりに測れている」というラベルです。何もブロックしません。",
  endKgi: "KGI を終了…",
  endKgiConfirm:
    "終了した KGI は削除も再開もできません。紐づく KPI は KGI を失います。",
  endKgiDo: "この KGI を終了する",
  endedNote: "終了した KGI は削除も再開もされません。",
  proposedTitle: "提案中の KGI",
  proposedHint:
    "（管理者以外が書いたもの。集計にもペース判定にも使われません）:",
  proposed: "提案",
  certifiedEmpty: "表示できる認定済みの KPI はありません。",
  uncertifiedEmpty: "未認定または認定が失効した KPI はありません。",
  servesKgi: (n) => `KGI: ${n}`,
  ofDuty: (n) => `Duty: ${n}`,
  stoppedEmpty:
    "停止した Duty、停滞中の Task、Hard Limit、測定の失敗はありません。",
  stoppedKinds: {
    stuck_task: "停滞中の Task",
    stopped_duty: "停止した Duty",
    failed_measurement: "測定の失敗",
    hard_limit: "Hard Limit に到達",
  },
  stuckReason: "カンバンで停滞中",
  dutyStops: {
    requester_left: "依頼者が離任しました。",
    hard_limit: "Hard Limit に達しました。",
    repeated_trigger_failure: "時刻トリガーが繰り返し失敗しました。",
  },
  dutyStopNext: {
    requester_left: "指名された後任か管理者が、設定 › Duty から再開できます。",
    hard_limit:
      "Budget を引き上げるか次の期間を待ち、設定 › Duty から有効に戻します。",
    repeated_trigger_failure:
      "トリガーを確認し、設定 › Duty から有効に戻します。",
  },
  lastGood: (value, at) => `最後の正常値 ${value}（${at}）`,
  viewIndicator: "指標を見る",
  dutyTasksEmpty: "表示できる Duty はありません。",
  colDuty: "Duty",
  colNode: "Node",
  colFinished: "完了",
  colChange: "前回から",
  finishedTotal: (n) => `完了 ${n} 件`,
  goalsEmpty: "表示できるゴール判定はありません。",
  goalMet: "達成",
  goalNotYet: "未達成",
  goalImpossible: "達成不可能",
  goalMetList: (n) => `達成 ${n} 件`,
  spendSince: (at) => `${at} から`,
  unpriced: (n) =>
    `価格のないモデル呼び出しが ${n} 件あり、この合計には含まれません。`,
  budgetsEmpty: "表示できる Budget はありません。",
  colScope: "対象",
  colBudget: "Budget",
  colWindow: "期間",
  colSpent: "支出",
  colUse: "消化状況",
  colStatus: "状態",
  budgetScopes: {
    tenant: "Tenant",
    node: "Node",
    duty: "Duty",
    self: "自分",
  },
  budgetWindows: { day: "日", month: "月", total: "総額", week: "週" },
  softAt: (v) => `Soft Limit ${v}`,
  hardAt: (v) => `Hard Limit ${v}`,
  noLimit: "上限なし",
  budgetOk: "範囲内",
  budgetSoft: "Soft Limit 超過",
  budgetHard: "Hard Limit 到達",
  topDuties: "支出の多い Duty（上位 5）",
  colSpend: "支出",
  topDutiesEmpty: "Duty の支出はまだ記録されていません。",
  noKgiEmpty: "表示できる Duty はすべて、有効な KGI に紐づいています。",
  noKgiReasons: {
    no_kpi: "KPI が宣言されていません",
    kgi_ended: "紐づく KGI が終了 — 付け替えが必要",
    kgi_proposed_or_missing: "紐づく KGI が提案中、または閲覧範囲外",
  },
  declareKpi: "KPI を宣言",
  about: "このレポートについて",
  aboutNoModel:
    "モデルを使わず、あなたが閲覧できる記録から、開いたときに作成しています。",
  aboutTz: (tz) => `時刻は ${tz} で表示しています。`,
  aboutRetention: (months) => `測定値の保存期間は ${months} か月です。`,
  aboutChange: "変化は、前回あなたがレポートを開いた時点からの差です。",
  leftOut: "このレポートから除外: ",
  andMore: (n) => ` ほか ${n} 件`,
  setupTitle: "レポートを使い始める",
  setupStep1: "数値の保存先を用意する",
  setupStep1Hint: "Node ごとに一度だけ。Node のほかのデータは変わりません。",
  setupNode: (n) => `${n} を準備`,
  setupDone: "準備済み",
  setupStep2: "最初の KGI を決める",
  setupStep2Hint: "気にかけている成果と、その目標値です。",
  setupStep3: "変化があったら知らせてもらう",
  setupStep3Hint: "フォロー中のものが変わったときだけ、ベルに通知が届きます。",
  notSetUp: (n) => `${n} ではレポートの準備がまだです。`,
  askAdmin: " Node の管理者に準備を依頼してください。",
  setUp: "準備する",
  foreign: (node, kind, id) =>
    `${node} には、レポートのものではない「${kind}」という Collection があります（${id}）。レポートはこれを読み書きしません。`,
  adopt: "レポートで使う",
  adoptConfirm: "この Collection をレポートで使いますか？",
  adoptConfirmMeasurement:
    " レポートが保存期間を設定し、古い測定値を失効させます。",
  retentionDrift: (s) =>
    `測定値の保存期間が Placement の設定と異なります: ${s}。`,
  retentionApply: (d) => `保存期間を適用（${d} 日）`,
  unset: "未設定",
  close: "閉じる",
  cancel: "キャンセル",
  kgiCreateTitle: "KGI を追加",
  kgiEditTitle: (n) => `KGI を編集: ${n}`,
  kpiCreateTitle: "KPI を追加",
  kpiEditTitle: (n) => `KPI を編集: ${n}`,
  measurementTitle: "値を手入力",
  followTitle: "通知設定",
  followEditTitle: (n) => `通知を編集: ${n}`,
  kgiNoRight: "KGI は Node の管理者または Tenant Administrator が設定します。",
  grpWhat: "何を目指すか",
  grpHow: "どう数えるか",
  grpMeasure: "どう測るか",
  grpAdvanced: "詳細設定",
  fName: "名前",
  fNamePh: "例: リリースした PR 数",
  fScope: "KGI の範囲",
  scopeNode: "Node の KGI",
  scopeTenant: (n) => `Tenant の KGI（default Node: ${n}）`,
  fNode: "Node",
  fUnit: "単位",
  fUnitPh: "例: 件、USD、時間",
  fDirection: "良い方向",
  dirHigher: "大きいほど良い",
  dirLower: "小さいほど良い",
  fTarget: "目標値",
  fPeriod: "期間",
  periodOpts: {
    week: "週",
    month: "月",
    quarter: "四半期",
    cumulative: "累計",
  },
  fAggregation: "集計方法",
  aggOpts: { sum: "合計", count: "件数", latest: "最新値", average: "平均" },
  fDeadline: "期限（任意、ISO-8601）",
  fDeadlineHint: "累計の KGI のみ。期限がなければペースは判定しません。",
  fMethod: "測定方法",
  methods: {
    certified_script: "認定済みの Script tool",
    marketplace_measurement: "Marketplace の測定",
    aidash_records: "Aidash の記録",
    manual_entry: "手入力",
    self_reported: "自己申告（モデル）",
  },
  fScript: "Script tool（id@version）",
  fMarketplace: "Marketplace の測定（id@version）",
  fTimeZone: "タイムゾーン",
  fPace: "ペース通知のしきい値（比率）",
  fPaceHint:
    "0.2 なら、ペースから 20% 以上ずれたときにフォロワーへ知らせます。",
  fSuccessor: "後任の ID（任意）",
  fSuccessorEdit: "後任の ID",
  successorHint: "あなたが離任したとき、この KGI を引き継ぎます。",
  successorNone: "（なし）",
  limitsHint: (count, limit, nodeLimit) =>
    `Tenant KGI: ${count}/${limit} ・ Node ごとの上限: ${nodeLimit}`,
  tenantOutside:
    "Tenant KGI は Tenant の default Node に置かれますが、あなたの閲覧範囲外です。",
  createKgi: "KGI を作成",
  saveChanges: "変更を保存",
  kgiEditHint: "測定方法を変えると、認定は失効し、元に戻りません。",
  carryOver:
    "この Marketplace バージョン変更後も認定を維持する（Version Carry-over）",
  kpiCreateHint: (limit) =>
    `KPI は Duty ごとに ${limit} 件まで。KPI は Duty の Node に置かれ、その Node の KGI か Tenant KGI に紐づきます。Node の管理者か Tenant Administrator が認定するまで「未認定」と表示されます。`,
  fDuty: "Duty",
  fServedKgi: "紐づける KGI",
  createKpi: "KPI を作成",
  kpiEditHint:
    "目標値だけの変更なら認定は維持されます。単位・方向・期間・集計方法・紐づく KGI・測定方法を変えると、認定は失効し、元に戻りません。",
  currentKgiGone: "現在の KGI（終了または閲覧範囲外）",
  saveKpi: "KPI を保存",
  fIndicator: "指標",
  indicatorEntry: (kind, name, unit, node) =>
    `${kind}: ${name}（単位 ${unit}、${node}）`,
  fValue: "値（指標の単位で）",
  writeMeasurement: "測定値を記録",
  manualHint:
    "値にはあなたの名前が記録されます。人が入力した値は KGI に反映されます。",
  followHint: (node) =>
    `通知の設定は Tenant の default Node（${node}）に保存されます。Report Duty はあなたのベルだけを鳴らし、モデルを使いません。ほかの Node の変化は、テナント管理者が「設定 > アプリ」でその Node を承認すると届きます。`,
  followYours: "設定済みの通知",
  followNew: "通知を追加",
  followScopeAll: "フォロー中のすべて",
  followUnreadable:
    "選んだ内容を読み取れなくなりました。編集して選び直してください。",
  followCounts: (nodes, duties, kgis) =>
    [
      [nodes, "Node"],
      [duties, "Duty"],
      [kgis, "KGI"],
    ]
      .filter(([count]) => (count as number) > 0)
      .map(([count, noun]) => `${noun} ${count} 件`)
      .join("、"),
  everyCompletion: "完了のたび",
  everyMinutes: (n) => `${n} 分ごとにまとめて`,
  reportDuty: (n) => `Report Duty: ${n}`,
  noReportDuty: "Report Duty は未作成（通知はまだ届きません）",
  createReportDuty: "Report Duty を作成",
  followEnd: "終了",
  fFollowName: "名前",
  followDefaultName: "マイレポート",
  fFollowScope: "対象",
  followAll: "フォロー中のすべて",
  followSelected: "下で選んだものだけ",
  followAllHint:
    "Tenant KGI、あなたが管理する Node の KGI、あなたが依頼した Duty です。",
  fNodes: "Node",
  fDuties: "Duty",
  fKgis: "KGI",
  fBatch: (min, max) => `Duty の完了をまとめる間隔（分、${min}〜${max}）`,
  fEveryTime: "まとめずに、Duty が完了するたびに知らせる",
  followPaceHint:
    "フォロー中の KGI は 1 日 1 回確認し、ペースから外れたときにも知らせます。",
  saveFollow: "通知を保存",
  addFollow: "通知を追加",
  tooManyDuties: (n, max) =>
    `この通知は ${n} 件の Duty を対象にしています。1 つの Report Duty が受け取れるのは ${max} 件までです。対象を減らしてください。`,
  recordProblem: (p) => {
    switch (p.code) {
      case "missing":
        return `${p.field} がありません`;
      case "unknown":
        return `${p.field} の値を読み取れません`;
      case "not_number":
        return `${p.field} が数値ではありません`;
      case "not_time":
        return `${p.field} が日時ではありません`;
      case "not_text":
        return `${p.field} が文字列ではありません`;
      case "duty_outside_node":
        return `「${p.name}」の Duty はこの Node にありません`;
    }
  },
  certifiedParts: {
    unit: "単位",
    direction: "方向",
    period: "期間",
    aggregation: "集計方法",
    kgiId: "紐づく KGI",
    measurementMethod: "測定方法",
    scriptToolVersion: "Script tool のバージョン",
    marketplaceVersion: "Marketplace のバージョン",
  },
  certificationReason: (r) => {
    const parts = (fields: string[]) =>
      fields.map((f) => ja.certifiedParts[f] ?? f).join("、");
    switch (r.code) {
      case "authority_unknown":
        return "認定の記録はありますが、認定者の権限を確認できません";
      case "history_gone":
        return `認定した v${r.version} は、保存されている履歴に残っていません`;
      case "changed":
        return [
          r.meaning.length > 0
            ? `意味が変わりました（${parts(r.meaning)}）`
            : "",
          r.measurement.length > 0
            ? `測り方が変わりました（${parts(r.measurement)}）`
            : "",
        ]
          .filter(Boolean)
          .join("。");
      case "no_marketplace_version":
        return "Marketplace のバージョンが選ばれていません";
      case "marketplace_not_measured":
        return `${r.pin} はまだ測定値を記録していません`;
    }
  },
  limitWarning: (w) => {
    const what =
      w.scope === "tenant_kgi"
        ? "Tenant KGI"
        : w.scope === "node_kgi"
          ? `Node ${w.name} の KGI`
          : `Duty「${w.name}」の KPI`;
    return `${what} が ${w.currentCount} 件あり、上限の ${w.limit} 件を超えています。自動では削除されません。`;
  },
  measurementFailed: "測定に失敗しました",
  spentOf: (amount, limit, currency) =>
    `支出 ${amount}${limit === null ? "" : ` / ${limit}`} ${currency}`,
  fieldRequired: (label) => `「${label}」を入力してください。`,
  fieldNumber: (label) => `「${label}」には数値を入力してください。`,
  fieldUnknown: (label) => `「${label}」の値が正しくありません。`,
  paceRange: "ペース通知のしきい値は、0 より大きく 1 以下にしてください。",
  badTimeZone: (v) => `「${v}」というタイムゾーンはありません。`,
  badDeadline: "期限は ISO-8601 形式の日時で入力してください。",
  badSuccessor: (id) =>
    `後任「${id}」は、あなたの閲覧範囲のメンバーではありません。`,
  changedSince: (version) =>
    `開いたあとに変更されています（現在 v${version}）。内容を確認し直してください。`,
  formUnreadable: "フォームを読み取れませんでした。",
  nodeOutside: "その Node は閲覧範囲外です。",
  collectionMissing: (node, kind) =>
    `${node} ではレポートの準備がまだです（${kind} 用の Collection がありません）。Node の管理者が準備できます。`,
  scriptPin: (pin) =>
    `「${pin}」は、Script tool を id@version の形で指定してください。`,
  scriptNotFound: (pin, node) =>
    `Script tool「${pin}」は ${node} にありません。`,
  modelNeverKgi: "モデルが書いた数値は KGI に使えません。",
  fScopeHint:
    "Tenant 全体の Task 数を測るには、テナント管理者が「設定 > アプリ」ですべての Node を承認する必要があります。",
  throughputNeedsAll:
    "テナント全体のスループットを KGI にできるのは、すべての Node のすべての Thread を読める人だけです。別の測定方法を選ぶか、読める人に頼んでください。",
  marketplacePin: "Marketplace の測定を id@version の形で指定してください。",
  notMarketplace: (pin) =>
    `「${pin}」はアプリに付属するもので、Marketplace の測定ではありません。`,
  limitReached: (limit, count) =>
    `上限の ${limit} 件に達しています（有効 ${count} 件）。どれかを終了するか、Tenant Administrator に上限の引き上げを依頼してください。`,
  setupForbidden: (node) =>
    `${node} でレポートを準備できるのは、その管理者だけです。`,
  adoptForbidden: (node) =>
    `${node} の Collection をレポートで使えるようにできるのは、その管理者だけです。`,
  adoptGone: "その Collection は、すでに確認待ちではありません。",
  retentionForbidden:
    "測定値の保存期間を変更できるのは、Tenant Administrator か Node の管理者だけです。",
  tenantKgiForbidden:
    "Tenant KGI を設定できるのは Tenant Administrator だけです。",
  nodeKgiForbidden: (node) =>
    `${node} の KGI を設定できるのは、その管理者だけです。`,
  kgiNotFound: "KGI が見つかりません。",
  kpiNotFound: "KPI が見つかりません。",
  followNotFound: "通知設定が見つかりません。",
  kgiForbidden: {
    edit: "この KGI を編集する権限がありません。",
    end: "この KGI を終了する権限がありません。",
    takeOver: "この KGI を引き継ぐ権限がありません。",
    certify: "この KGI を認定する権限がありません。",
  },
  kgiIsEnded: "終了した KGI は編集も再開もできません。",
  notAwaitingTakeover: "この KGI は引き継ぎ待ちではありません。",
  kgiNotServable: (node) =>
    `${node} の KPI を紐づけられるのは、その Node の有効な KGI か Tenant KGI だけです。`,
  dutyOutside: "その Duty は閲覧範囲外です。",
  kpiCertifyForbidden:
    "KPI を認定できるのは、Tenant Administrator か、Duty の Node の管理者だけです。",
  indicatorUnknown: "閲覧範囲にある、終了していない指標を選んでください。",
  followOutside:
    "Report Duty は Tenant の default Node に置かれますが、あなたの閲覧範囲外です。",
  followNotSetUp: (node) =>
    `${node} ではレポートの準備がまだです。その Node の管理者が準備できます。`,
  followNoPage: "この Placement には、通知から開けるページがありません。",
  selectionOutside: "選択したものに、閲覧範囲外のものが含まれています。",
  selectionEmpty: "Node、Duty、KGI のいずれかを 1 つ以上選んでください。",
  batchRange: (min, max) =>
    `まとめる間隔は ${min}〜${max} 分の整数で入力してください。`,
  nameTooLong: (max) => `名前は ${max} 文字以内にしてください。`,
  notFound: "見つかりません。",
  noSession: "閲覧者のセッションがありません。ページを開き直してください。",
  methodNotAllowed: "この操作は使えません。",
  apiRefused: (code, message) => {
    const known: Record<string, string> = {
      UNAUTHORIZED:
        "セッションの期限が切れました。ページを開き直してください。",
      FORBIDDEN: "この操作の権限がありません。",
      NOT_FOUND: "対象が見つかりません。",
      VERSION_CONFLICT: "ほかの変更と重なりました。もう一度お試しください。",
      CONFLICT: "ほかの変更と重なりました。もう一度お試しください。",
      LIMIT_EXCEEDED: "Aidash の上限に達しました。",
      INVALID: "Aidash が内容を受け付けませんでした。",
    };
    return `${known[code] ?? "Aidash に接続できませんでした。"}（${message}）`;
  },
  fCollection: "Collection",
  fKind: "種類",
  fBatchInterval: "まとめる間隔",
  fKgiName: "名前",
  fKpiName: "名前",
  fNumber: "値",
  fPaceShort: "ペース通知のしきい値",
  fDirectionShort: "良い方向",
  didSetUp: (node) => `${node} でレポートの準備ができました。`,
  didAdopt: (kind, node) =>
    `${node} の ${kind} Collection をレポートで使います。`,
  didRetention: (days, nodes, expired) =>
    `${
      nodes.length > 0
        ? `測定値の保存期間を ${days} 日にしました: ${nodes.join("、")}。`
        : `管理しているすべての Node で、保存期間はすでに ${days} 日です。`
    }${expired > 0 ? `古い測定値 ${expired} 件を失効させました。` : ""}`,
  didCreateKgi: (name) => `KGI「${name}」を作成しました。`,
  didUpdateKgi: (name) => `KGI「${name}」を更新しました。`,
  didEndKgi: (name) =>
    `KGI「${name}」を終了しました。紐づく KPI には「KGI は終了」と表示されます。`,
  didTakeOver: (name) => `KGI「${name}」を引き継ぎました。`,
  didCertifyKgi: (name, version) =>
    `KGI「${name}」の測定を v${version} で認定しました。`,
  didCreateKpi: (name) =>
    `KPI「${name}」を作成しました（認定されるまで「未認定」と表示されます）。`,
  didUpdateKpi: (name) => `KPI「${name}」を更新しました。`,
  didCertifyKpi: (name, version) =>
    `KPI「${name}」を v${version} で認定しました。`,
  didMeasure: (value, unit, name) =>
    `「${name}」に測定値（${value} ${unit}）を記録しました。`,
  didAddFollow: (name) =>
    `通知「${name}」を追加しました。通知を受け取るには、続けて Report Duty を作成してください。`,
  didSaveFollow: (name) => `通知「${name}」を保存しました。`,
  dutyKeepsOwn: (name, interval) =>
    `Report Duty「${name}」が受け取る Duty${interval ? "と、まとめ方" : ""}は、自動では変わりません。変更した場合は、Duty も編集してください。`,
  didEndFollow: (name) =>
    `通知「${name}」を終了しました。Report Duty からの通知は届かなくなります。`,
  noticeTitle: (name, total) => `${name}: 変化 ${total} 件`,
  noticeUntoldTitle: (name) => `${name}: 変化がありました`,
  noticeUntold:
    "前回の確認で変化がありました。レポートを開いて確認してください。",
  noticeMore: (n) => `ほか ${n} 件`,
  noticePace: (name, pct, over, target) =>
    target
      ? `${name}: 目標${over ? "を" : "に"} ${pct}% ${over ? "超過" : "未達"}`
      : `${name}: ペースより ${pct}% ${over ? "超過" : "遅れ"}`,
  noticeWaiting: (what) => `対応待ち: ${what}`,
  noticeFinished: (duty, count) => `${duty}: 完了 Task ${count} 件`,
};

export function messages(locale: string | null | undefined): Messages {
  return langOf(locale) === "ja" ? ja : en;
}
