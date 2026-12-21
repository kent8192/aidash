import {
  aggregateMeasurements,
  buildReport,
  type CertificationData,
  type DecisionItem,
  diffSnapshots,
  type DutyItem,
  evaluateCertification,
  evaluateKgiCertification,
  evaluatePace,
  type KgiData,
  type KpiData,
  type MeasurementData,
  type PersonInfo,
  REPORT_SECTION_ORDER,
  type RecordEntry,
  resolvePeriodBounds,
  retentionMonthsToDays,
  type SpendSummary,
  type TaskItem,
  type ViewerContext,
} from "./logic.ts";
import { createHandler, renderReportHtml } from "./server.ts";
import { routeReport, type ReportRouterInput } from "./tools/report_router.ts";

const REPORT_ROUTER_EXAMPLE_TESTS = [
  {
    name: "no_change_emits_no_notification",
    input: {
      previous_snapshot: {
        pending_decisions: [],
        kgis: [
          {
            id: "kgi-1",
            node: "default",
            name: "Shipped PRs",
            current: 5,
            target: 10,
            pace_status: "on_track",
            lifecycle: "active",
            last_failed_at: null,
          },
        ],
        kpis: [],
        stopped_work: [],
        duty_finished_tasks: [],
        goal_judgments: [],
        spend_total: 10,
        budget_statuses: [],
      },
      current_snapshot: {
        pending_decisions: [],
        kgis: [
          {
            id: "kgi-1",
            node: "default",
            name: "Shipped PRs",
            current: 5,
            target: 10,
            pace_status: "on_track",
            lifecycle: "active",
            last_failed_at: null,
          },
        ],
        kpis: [],
        stopped_work: [],
        duty_finished_tasks: [],
        goal_judgments: [],
        spend_total: 10,
        budget_statuses: [],
      },
      scope: {
        mode: "all_followed",
        kgi_ids: ["kgi-1"],
        node_ids: [],
        duty_ids: [],
      },
      check_pace: true,
      report_link: "/apps/reports",
    },
    expected_output: {
      should_notify: false,
      notifications: [],
      changes: [],
      pace_alerts: [],
      summary: "No changes in followed items.",
      uses_model: false,
    },
  },
  {
    name: "kgi_change_emits_bell_notification",
    input: {
      previous_snapshot: {
        pending_decisions: [],
        kgis: [
          {
            id: "kgi-1",
            node: "default",
            name: "Shipped PRs",
            current: 5,
            target: 10,
            pace_status: "on_track",
            lifecycle: "active",
            last_failed_at: null,
          },
        ],
        kpis: [],
        stopped_work: [],
        duty_finished_tasks: [],
        goal_judgments: [],
        spend_total: 10,
        budget_statuses: [],
      },
      current_snapshot: {
        pending_decisions: [],
        kgis: [
          {
            id: "kgi-1",
            node: "default",
            name: "Shipped PRs",
            current: 7,
            target: 10,
            pace_status: "on_track",
            lifecycle: "active",
            last_failed_at: null,
          },
        ],
        kpis: [],
        stopped_work: [],
        duty_finished_tasks: [],
        goal_judgments: [],
        spend_total: 10,
        budget_statuses: [],
      },
      scope: {
        mode: "all_followed",
        kgi_ids: ["kgi-1"],
        node_ids: [],
        duty_ids: [],
      },
      check_pace: false,
      report_link: "/apps/reports",
    },
    expected_output: {
      should_notify: true,
      notifications: [
        {
          channel: "bell",
          title: "Report updated (1 change)",
          body: "KGI Shipped PRs updated (5 -> 7)",
          link: "/apps/reports",
        },
      ],
      changes: [
        {
          kind: "kgi",
          id: "kgi-1",
          summary: "KGI Shipped PRs updated (5 -> 7)",
        },
      ],
      pace_alerts: [],
      summary: "KGI Shipped PRs updated (5 -> 7)",
      uses_model: false,
    },
  },
];

function assert(
  condition: unknown,
  message = "expected condition to be truthy",
): asserts condition {
  if (!condition) throw new Error(`Assertion failed: ${message}`);
}

function assertEquals<T>(actual: T, expected: T, message = ""): void {
  const a = JSON.stringify(actual);
  const e = JSON.stringify(expected);
  if (a !== e) {
    throw new Error(`${message ? message + ": " : ""}expected ${e}, got ${a}`);
  }
}

const NOW = new Date("2026-12-16T12:00:00Z");

const PEOPLE: PersonInfo[] = [
  {
    id: "admin-1",
    displayName: "Alice Admin",
    kind: "member",
    isTenantAdmin: true,
    nodeRoles: { "node-default": "admin", "node-eng": "admin" },
  },
  {
    id: "node-admin-1",
    displayName: "Bob Eng Admin",
    kind: "member",
    isTenantAdmin: false,
    nodeRoles: { "node-default": "member", "node-eng": "admin" },
  },
  {
    id: "member-1",
    displayName: "Carol Member",
    kind: "member",
    isTenantAdmin: false,
    nodeRoles: { "node-default": "member", "node-eng": "member" },
  },
  {
    id: "leaver-1",
    displayName: "Dana Left",
    kind: "member",
    isTenantAdmin: false,
    nodeRoles: { "node-eng": "admin" },
    left: true,
  },
  {
    id: "agent-1",
    displayName: "Worker Agent",
    kind: "agent",
    isTenantAdmin: false,
    nodeRoles: {},
  },
];

function makeViewer(overrides?: Partial<ViewerContext>): ViewerContext {
  return {
    subject: "admin-1",
    displayName: "Alice Admin",
    timeZone: "Asia/Tokyo",
    locale: "en",
    tenantName: "Acme Corp",
    tenantDefaultTimeZone: "UTC",
    defaultNode: "node-default",
    readableNodes: ["node-default", "node-eng"],
    isTenantAdmin: true,
    administeredNodes: ["node-default", "node-eng"],
    ...overrides,
  };
}

function makeKgi(
  id: string,
  node: string,
  createdBy: string,
  data: Partial<KgiData>,
): RecordEntry<KgiData> {
  return {
    id,
    node,
    version: 1,
    createdBy,
    createdAt: "2026-12-01T00:00:00Z",
    updatedBy: createdBy,
    updatedAt: "2026-12-01T00:00:00Z",
    provenance: { writerKind: "person", writerId: createdBy },
    data: {
      scope: node === "node-default" ? "tenant" : "node",
      name: `KGI ${id}`,
      unit: "tasks",
      direction: "higher_is_better",
      target: 100,
      period: "month",
      aggregation: "sum",
      timeZone: "UTC",
      measurementMethod: "certified_script",
      status: "active",
      ...data,
    },
  };
}

function makeKpi(
  id: string,
  node: string,
  kgiId: string,
  dutyId: string,
  data?: Partial<KpiData>,
  version = 1,
): RecordEntry<KpiData> {
  return {
    id,
    node,
    version,
    createdBy: "agent-1",
    createdAt: "2026-12-01T00:00:00Z",
    updatedBy: "agent-1",
    updatedAt: "2026-12-01T00:00:00Z",
    provenance: { writerKind: "agent", writerId: "agent-1", runId: "run-1" },
    data: {
      name: `KPI ${id}`,
      unit: "tasks",
      direction: "higher_is_better",
      target: 20,
      period: "month",
      aggregation: "sum",
      timeZone: "UTC",
      measurementMethod: "certified_script",
      scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
      kgiId,
      dutyId,
      status: "active",
      ...data,
    },
  };
}

function makeMeasurement(
  id: string,
  node: string,
  indicatorId: string,
  value: number | null,
  overrides?: Partial<RecordEntry<MeasurementData>> & {
    dataOverrides?: Partial<MeasurementData>;
  },
): RecordEntry<MeasurementData> {
  const { dataOverrides, ...entryOverrides } = overrides ?? {};
  return {
    id,
    node,
    version: 1,
    createdBy: "admin-1",
    createdAt: "2026-12-10T03:00:00Z",
    updatedBy: "admin-1",
    updatedAt: "2026-12-10T03:00:00Z",
    provenance: {
      writerKind: "script_tool",
      writerId: "admin-1",
      runId: "run-meas",
      scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
    },
    ...entryOverrides,
    data: {
      indicatorId,
      value,
      unit: "tasks",
      status: "ok",
      measuredAt: "2026-12-10T03:00:00Z",
      ...dataOverrides,
    },
  };
}

function makeSpend(): SpendSummary {
  return {
    periodTotal: 150,
    currency: "USD",
    budgets: [
      {
        scope: "tenant",
        label: "Tenant Monthly",
        spent: 150,
        limit: 200,
        softLimit: 120,
        hardLimit: 200,
      },
      {
        scope: "node",
        label: "node-eng",
        node: "node-eng",
        spent: 90,
        limit: 80,
        softLimit: 60,
        hardLimit: 80,
      },
    ],
  };
}

Deno.test(
  "renders all 9 sections in exact order with proper folding and XSS escaping",
  () => {
    const duties: DutyItem[] = Array.from({ length: 6 }, (_, i) => ({
      id: `duty-${i + 1}`,
      name: `Duty ${i + 1}`,
      node: "node-eng",
      requesterId: "admin-1",
      enabled: true,
      finishedTasksCount: i + 1,
      previousFinishedTasksCount: i,
      spend: (i + 1) * 10,
      previousSpend: i * 10,
    }));
    duties[0].stoppedReason = "repeated_trigger_failure";

    const tasks: TaskItem[] = [
      {
        id: "task-stuck",
        title: `<script>alert(1)</script>`,
        node: "node-eng",
        cardId: "card-1",
        status: "running",
        column: "stuck",
        stuck: true,
        stuckReason: "waiting on runner",
        goalJudgment: "not_yet_met",
      },
      {
        id: "task-met",
        title: "Goal met task",
        node: "node-eng",
        cardId: "card-2",
        status: "done",
        column: "done",
        goalJudgment: "met",
      },
      {
        id: "task-imp",
        title: "Goal impossible task",
        node: "node-eng",
        cardId: "card-3",
        status: "failed",
        column: "done",
        goalJudgment: "impossible",
      },
    ];

    const report = buildReport({
      viewer: makeViewer(),
      now: NOW,
      people: PEOPLE,
      kgis: [
        makeKgi("kgi-1", "node-default", "admin-1", {
          scope: "tenant",
          name: `Shipped <b>PRs</b>`,
        }),
      ],
      kpis: [
        makeKpi("kpi-cert", "node-eng", "kgi-1", "duty-2"),
        makeKpi("kpi-uncert", "node-eng", "kgi-1", "duty-3"),
      ],
      measurements: [makeMeasurement("m-1", "node-default", "kgi-1", 40)],
      certifications: [
        {
          id: "cert-1",
          node: "node-eng",
          version: 1,
          createdBy: "admin-1",
          createdAt: "2026-12-02T00:00:00Z",
          updatedBy: "admin-1",
          updatedAt: "2026-12-02T00:00:00Z",
          data: {
            kpiId: "kpi-cert",
            certifiedVersion: 1,
            certifiedBy: "admin-1",
            certifiedAt: "2026-12-02T00:00:00Z",
            certifierRole: "tenant_admin",
            snapshot: {
              unit: "tasks",
              direction: "higher_is_better",
              period: "month",
              aggregation: "sum",
              kgiId: "kgi-1",
              measurementMethod: "certified_script",
              scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
            },
          },
        },
      ],
      decisions: [
        {
          id: "dec-1",
          kind: "human_request",
          title: "Approve release",
          cardId: "card-9",
          node: "node-eng",
          waitedSeconds: 3600,
        },
      ],
      tasks,
      duties,
      spend: makeSpend(),
    });

    assertEquals(report.usesModel, false);
    assertEquals(report.spend.topDuties.length, 5);
    assertEquals(
      report.spend.topDuties.map((d) => d.dutyId),
      ["duty-6", "duty-5", "duty-4", "duty-3", "duty-2"],
    );
    assert(
      report.stoppedWork.some((s) => s.kind === "hard_limit"),
      "expected Hard Limit alert in stopped work",
    );
    assert(
      report.stoppedWork.some((s) => s.kind === "stuck_task"),
      "expected stuck task in stopped work",
    );
    assert(
      report.stoppedWork.some((s) => s.kind === "stopped_duty"),
      "expected stopped Duty in stopped work",
    );

    const html = renderReportHtml(report);
    const indices = REPORT_SECTION_ORDER.map((id) =>
      html.indexOf(`data-section-id="${id}"`),
    );
    for (let i = 0; i < indices.length; i++) {
      assert(indices[i] >= 0, `missing section ${REPORT_SECTION_ORDER[i]}`);
      if (i > 0) {
        assert(
          indices[i] > indices[i - 1],
          `section ${REPORT_SECTION_ORDER[i]} out of order`,
        );
      }
    }

    // Pending decisions and KGIs use <section> (never foldable)
    assert(
      html.includes(
        `<section class="rp-section" data-section-id="pending_decisions">`,
      ),
    );
    assert(
      html.includes(`<section class="rp-section" data-section-id="kgis">`),
    );
    // Uncertified KPIs folded by default (no `open` attribute)
    assert(
      html.includes(
        `<details class="rp-section" data-section-id="uncertified_kpis">`,
      ),
      "uncertified_kpis must be folded by default",
    );
    assert(
      !html.includes(
        `<details class="rp-section" data-section-id="uncertified_kpis" open`,
      ),
      "uncertified_kpis must not start open",
    );
    // XSS neutralized
    assert(!html.includes("<script>alert(1)</script>"));
    assert(html.includes("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert(html.includes("Shipped &lt;b&gt;PRs&lt;/b&gt;"));
    // Report Duty template bridge points to Tenant's default Node
    assert(
      html.includes(
        `data-open-target="duty_template" data-open-id="reports.follow" data-open-node="node-default"`,
      ),
    );
  },
);

Deno.test(
  "model-written measurements never move KGI totals; script tool and person values do",
  () => {
    const report = buildReport({
      viewer: makeViewer(),
      now: NOW,
      people: PEOPLE,
      kgis: [
        makeKgi("kgi-1", "node-default", "admin-1", {
          scope: "tenant",
          target: 100,
        }),
        makeKgi("kgi-proposed", "node-default", "member-1", {
          scope: "tenant",
          name: "Unauthorized KGI",
        }),
      ],
      kpis: [makeKpi("kpi-1", "node-eng", "kgi-1", "duty-1")],
      measurements: [
        // Script tool measurement (has runId + scriptToolVersion -> COUNTED)
        makeMeasurement("m-script", "node-default", "kgi-1", 30, {
          provenance: {
            writerKind: "script_tool",
            writerId: "admin-1",
            runId: "run-1",
            scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
          },
        }),
        // Manual person measurement -> COUNTED
        makeMeasurement("m-person", "node-default", "kgi-1", 15, {
          provenance: {
            writerKind: "person",
            writerId: "admin-1",
            runId: null,
            scriptToolVersion: null,
          },
        }),
        // Model-written Run measurement (no scriptToolVersion) -> EXCLUDED from KGI!
        makeMeasurement("m-model", "node-default", "kgi-1", 999, {
          createdBy: "agent-1",
          provenance: {
            writerKind: "model",
            writerId: "agent-1",
            runId: "run-llm",
            scriptToolVersion: null,
          },
        }),
        // Run output with no explicit writerKind and no scriptToolVersion -> EXCLUDED!
        makeMeasurement("m-run-only", "node-default", "kgi-1", 500, {
          createdBy: "admin-1",
          provenance: {
            writerId: "admin-1",
            runId: "run-unattributed",
            scriptToolVersion: null,
          },
        }),
        // Model-written KPI value -> SHOWN as self-reported
        makeMeasurement("m-kpi-model", "node-eng", "kpi-1", 12, {
          createdBy: "agent-1",
          provenance: {
            writerKind: "model",
            writerId: "agent-1",
            runId: "run-llm-2",
          },
        }),
      ],
      certifications: [],
      decisions: [],
      tasks: [],
      duties: [],
      spend: { periodTotal: 0, currency: "USD", budgets: [] },
    });

    assertEquals(report.kgis.length, 1);
    assertEquals(report.kgis[0].currentValue, 45);
    assertEquals(report.kgis[0].excludedModelCount, 2);
    assertEquals(report.proposedKgis.length, 1);
    assertEquals(report.proposedKgis[0].authorityLabel, "proposed");
    assertEquals(report.uncertifiedKpis[0].currentValue, 12);
    assertEquals(report.uncertifiedKpis[0].selfReported, true);
  },
);

Deno.test(
  "certification survives target-only edits and certifier leaving, lapses on unit or method change",
  () => {
    const baseSnap = {
      unit: "tasks",
      direction: "higher_is_better" as const,
      period: "month" as const,
      aggregation: "sum" as const,
      kgiId: "kgi-1",
      measurementMethod: "certified_script" as const,
      scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
      marketplaceVersion: null,
    };
    const makeCert = (
      kpiId: string,
      certifierId = "leaver-1",
    ): RecordEntry<CertificationData> => ({
      id: `cert-${kpiId}`,
      node: "node-eng",
      version: 1,
      createdBy: certifierId,
      createdAt: "2026-12-02T00:00:00Z",
      updatedBy: certifierId,
      updatedAt: "2026-12-02T00:00:00Z",
      data: {
        kpiId,
        certifiedVersion: 1,
        certifiedBy: certifierId,
        certifiedAt: "2026-12-02T00:00:00Z",
        certifierRole: "node_admin",
        snapshot: baseSnap,
      },
    });

    const report = buildReport({
      viewer: makeViewer(),
      now: NOW,
      people: PEOPLE,
      kgis: [makeKgi("kgi-1", "node-eng", "node-admin-1", { scope: "node" })],
      kpis: [
        // Target-only edit (v2) + certifier left -> MUST STAY CERTIFIED!
        makeKpi("kpi-target", "node-eng", "kgi-1", "duty-1", { target: 50 }, 2),
        // Unit changed -> INVALIDATED!
        makeKpi(
          "kpi-unit",
          "node-eng",
          "kgi-1",
          "duty-1",
          { unit: "hours" },
          2,
        ),
        // Measurement method changed -> INVALIDATED!
        makeKpi(
          "kpi-method",
          "node-eng",
          "kgi-1",
          "duty-1",
          { measurementMethod: "manual_entry", scriptToolVersion: null },
          2,
        ),
        // Script version changed -> INVALIDATED!
        makeKpi(
          "kpi-script-ver",
          "node-eng",
          "kgi-1",
          "duty-1",
          { scriptToolVersion: "aidash.reports.measure-throughput@2.0.0" },
          2,
        ),
        // Marketplace version changed WITH carry-over -> STAYS CERTIFIED!
        makeKpi(
          "kpi-mp-carry",
          "node-eng",
          "kgi-1",
          "duty-1",
          {
            measurementMethod: "marketplace_measurement",
            scriptToolVersion: null,
            marketplaceVersion: "1.1.0",
            marketplaceCarryOver: true,
          },
          2,
        ),
      ],
      measurements: [],
      certifications: [
        makeCert("kpi-target", "leaver-1"),
        makeCert("kpi-unit", "admin-1"),
        makeCert("kpi-method", "admin-1"),
        makeCert("kpi-script-ver", "admin-1"),
        {
          ...makeCert("kpi-mp-carry", "admin-1"),
          data: {
            ...makeCert("kpi-mp-carry", "admin-1").data,
            snapshot: {
              ...baseSnap,
              measurementMethod: "marketplace_measurement",
              scriptToolVersion: null,
              marketplaceVersion: "1.0.0",
            },
          },
        },
      ],
      decisions: [],
      tasks: [],
      duties: [],
      spend: { periodTotal: 0, currency: "USD", budgets: [] },
    });

    const certIds = report.certifiedKpis.map((k) => k.id).sort();
    assertEquals(certIds, ["kpi-mp-carry", "kpi-target"]);
    const kept = report.certifiedKpis.find((k) => k.id === "kpi-target")!;
    assertEquals(kept.certification.certifierLeft, true);
    assertEquals(kept.certification.certifiedVersion, 1);

    const unitKpi = report.uncertifiedKpis.find((k) => k.id === "kpi-unit")!;
    assertEquals(unitKpi.certification.state, "invalidated");
    assert(unitKpi.certification.reason?.includes("unit"));

    const methodKpi = report.uncertifiedKpis.find(
      (k) => k.id === "kpi-method",
    )!;
    assertEquals(methodKpi.certification.state, "invalidated");
    assert(methodKpi.certification.reason?.includes("measurement method"));

    const scriptKpi = report.uncertifiedKpis.find(
      (k) => k.id === "kpi-script-ver",
    )!;
    assertEquals(scriptKpi.certification.state, "invalidated");
    assert(scriptKpi.certification.reason?.includes("script version"));
  },
);

Deno.test(
  "pace evaluation handles normal, lower-is-better, cumulative no-deadline, and latest-value rules",
  () => {
    // Dec 16 12:00 UTC in 31-day December -> elapsed share = 15.5 / 31 = 0.5
    const midMonth = new Date("2026-12-16T12:00:00Z");

    // Higher is better: expected = 100 * 0.5 = 50. 40 is exactly 20% behind -> alert!
    const behind = evaluatePace({
      target: 100,
      current: 40,
      direction: "higher_is_better",
      period: "month",
      aggregation: "sum",
      now: midMonth,
    });
    assertEquals(behind.status, "behind_pace");

    // 41 is 18% behind -> on track
    const onTrack = evaluatePace({
      target: 100,
      current: 41,
      direction: "higher_is_better",
      period: "month",
      aggregation: "sum",
      now: midMonth,
    });
    assertEquals(onTrack.status, "on_track");

    // Custom threshold 0.1 (10%): 41 is 18% behind -> alert!
    const customThreshold = evaluatePace({
      target: 100,
      current: 41,
      direction: "higher_is_better",
      period: "month",
      aggregation: "sum",
      now: midMonth,
      threshold: 0.1,
    });
    assertEquals(customThreshold.status, "behind_pace");

    // Lower is better: expected = 50. 60 is exactly 20% over -> alert!
    const over = evaluatePace({
      target: 50,
      current: 60,
      direction: "lower_is_better",
      period: "month",
      aggregation: "sum",
      now: new Date("2026-12-31T23:59:59.999Z"),
    });
    assertEquals(over.status, "over_pace");

    // Cumulative without deadline -> skipped!
    const cumulativeNoDeadline = evaluatePace({
      target: 100,
      current: 1,
      direction: "higher_is_better",
      period: "cumulative",
      aggregation: "sum",
      deadline: null,
      now: midMonth,
    });
    assertEquals(cumulativeNoDeadline.status, "not_applicable");
    assertEquals(cumulativeNoDeadline.reason, "cumulative without deadline");

    // Latest-value compares directly against target (no elapsed share)
    const latestBehind = evaluatePace({
      target: 100,
      current: 80,
      direction: "higher_is_better",
      period: "month",
      aggregation: "latest",
      now: midMonth,
    });
    assertEquals(latestBehind.status, "behind_pace");

    const latestLowerOver = evaluatePace({
      target: 100,
      current: 120,
      direction: "lower_is_better",
      period: "month",
      aggregation: "latest",
      now: midMonth,
    });
    assertEquals(latestLowerOver.status, "over_pace");
  },
);

Deno.test(
  "KGI leaving takeover, awaiting takeover decision, and ending lifecycle",
  () => {
    const kgis = [
      // Owner left WITH active successor -> taken_over
      makeKgi("kgi-taken", "node-eng", "leaver-1", {
        scope: "node",
        ownerId: "leaver-1",
        successorId: "node-admin-1",
      }),
      // Owner left WITHOUT successor -> awaiting_takeover + pending decision for admin
      makeKgi("kgi-orphan", "node-eng", "leaver-1", {
        scope: "node",
        ownerId: "leaver-1",
        successorId: null,
      }),
      // Ended KGI -> KPI shows "KGI ended", Duty listed as serving no KGI
      makeKgi("kgi-ended", "node-default", "admin-1", {
        scope: "tenant",
        status: "ended",
      }),
    ];
    const duties: DutyItem[] = [
      {
        id: "duty-ended",
        name: "Duty linked to ended KGI",
        node: "node-eng",
        requesterId: "admin-1",
        enabled: true,
        finishedTasksCount: 2,
      },
      {
        id: "duty-none",
        name: "Duty with no KPI",
        node: "node-eng",
        requesterId: "admin-1",
        enabled: true,
        finishedTasksCount: 0,
      },
    ];
    const kpis = [makeKpi("kpi-ended", "node-eng", "kgi-ended", "duty-ended")];

    // Admin sees kgi_takeover pending decision
    const adminReport = buildReport({
      viewer: makeViewer(),
      now: NOW,
      people: PEOPLE,
      kgis,
      kpis,
      measurements: [],
      certifications: [],
      decisions: [],
      tasks: [],
      duties,
      spend: { periodTotal: 0, currency: "USD", budgets: [] },
    });
    assertEquals(
      adminReport.kgis.find((k) => k.id === "kgi-taken")?.lifecycle,
      "taken_over",
    );
    assertEquals(
      adminReport.kgis.find((k) => k.id === "kgi-taken")?.effectiveOwnerId,
      "node-admin-1",
    );
    assertEquals(
      adminReport.kgis.find((k) => k.id === "kgi-orphan")?.lifecycle,
      "awaiting_takeover",
    );
    assertEquals(
      adminReport.kgis.find((k) => k.id === "kgi-orphan")?.measurementStopped,
      true,
    );
    assert(
      adminReport.pendingDecisions.some(
        (d) => d.kind === "kgi_takeover" && d.id === "kgi-takeover:kgi-orphan",
      ),
    );
    assertEquals(adminReport.uncertifiedKpis[0].kgiEnded, true);
    assertEquals(
      adminReport.dutiesWithoutKgi.map((d) => `${d.dutyId}:${d.reason}`).sort(),
      ["duty-ended:kgi_ended", "duty-none:no_kpi"],
    );

    // Regular member does NOT see kgi_takeover pending decision
    const memberReport = buildReport({
      viewer: makeViewer({
        subject: "member-1",
        isTenantAdmin: false,
        administeredNodes: [],
      }),
      now: NOW,
      people: PEOPLE,
      kgis,
      kpis,
      measurements: [],
      certifications: [],
      decisions: [],
      tasks: [],
      duties,
      spend: { periodTotal: 0, currency: "USD", budgets: [] },
    });
    assert(
      !memberReport.pendingDecisions.some((d) => d.kind === "kgi_takeover"),
      "regular member must not receive admin kgi_takeover decisions",
    );
  },
);

Deno.test(
  "limit warnings surface over-limit records without deleting anything",
  () => {
    const kgis = [1, 2, 3, 4].map((n) =>
      makeKgi(`t-${n}`, "node-default", "admin-1", { scope: "tenant" }),
    );
    const report = buildReport({
      viewer: makeViewer(),
      settings: {
        limits: { tenant_kgi: 3, node_kgi: 2, duty_kpi: 1 },
      },
      now: NOW,
      people: PEOPLE,
      kgis,
      kpis: [
        makeKpi("kpi-1", "node-eng", "t-1", "d-1"),
        makeKpi("kpi-2", "node-eng", "t-1", "d-1"),
      ],
      measurements: [],
      certifications: [],
      decisions: [],
      tasks: [],
      duties: [],
      spend: { periodTotal: 0, currency: "USD", budgets: [] },
    });

    assertEquals(report.kgis.length, 4);
    assert(
      report.limitWarnings.some(
        (w) => w.scope === "tenant_kgi" && w.excess === 1,
      ),
    );
    assert(
      report.limitWarnings.some(
        (w) => w.scope === "duty_kpi" && w.excess === 1,
      ),
    );
  },
);

Deno.test(
  "report_router passes every example test and emits zero notifications when unchanged",
  () => {
    for (const example of REPORT_ROUTER_EXAMPLE_TESTS) {
      const out = routeReport(example.input as unknown as ReportRouterInput);
      assertEquals<unknown>(
        out,
        example.expected_output,
        `example ${example.name}`,
      );
    }

    // Daily pace alert fires even when numeric values did not change
    const snap = {
      pending_decisions: [],
      kgis: [
        {
          id: "kgi-1",
          node: "node-default",
          name: "Latency",
          current: 150,
          target: 100,
          pace_status: "over_pace" as const,
          lifecycle: "active" as const,
          last_failed_at: null,
        },
      ],
      kpis: [],
      stopped_work: [],
      duty_finished_tasks: [],
      goal_judgments: [],
      spend_total: 0,
      budget_statuses: [],
    };
    const quiet = diffSnapshots(
      snap,
      snap,
      { mode: "all_followed" },
      { checkPace: false },
    );
    assertEquals(quiet.should_notify, false);
    const paceAlert = diffSnapshots(
      snap,
      snap,
      { mode: "all_followed" },
      { checkPace: true },
    );
    assertEquals(paceAlert.should_notify, true);
    assertEquals(paceAlert.pace_alerts.length, 1);
  },
);

Deno.test(
  "HTTP handler enforces auth, limits (3/3/3 -> 422), and writes follow Records to default Node",
  async () => {
    const existingTenantKgis = [1, 2, 3].map((n) => ({
      id: `t-${n}`,
      collectionId: "c-kgi",
      version: 1,
      data: {
        scope: "tenant",
        name: `Tenant KGI ${n}`,
        unit: "tasks",
        direction: "higher_is_better",
        target: 10,
        period: "month",
        aggregation: "sum",
        timeZone: "UTC",
        measurementMethod: "certified_script",
        status: "active",
      },
      createdBy: "admin-1",
      createdAt: "2026-12-01T00:00:00Z",
      updatedBy: "admin-1",
      updatedAt: "2026-12-01T00:00:00Z",
    }));

    const mutations: Array<{
      query: string;
      variables: Record<string, unknown>;
    }> = [];
    const mockFetch: typeof globalThis.fetch = async (_input, init) => {
      const body = JSON.parse(String(init?.body ?? "{}")) as {
        query: string;
        variables?: Record<string, unknown>;
      };
      const vars = body.variables ?? {};
      if (body.query.includes("placementSettings")) {
        return Response.json({
          data: {
            placementSettings: {
              placementId: "p-reports",
              node: "node-default",
              name: "Reports",
              settings: { limits: { tenant_kgi: 3, node_kgi: 3, duty_kpi: 3 } },
            },
          },
        });
      }
      if (body.query.includes("ReportsContext")) {
        assert(
          !body.query.includes("defaultNode"),
          "tenant must not query removed defaultNode field",
        );
        const budgetsBlock =
          body.query.match(/budgets\s*\{([^}]*)\}/)?.[1] ?? "";
        assert(
          !budgetsBlock.includes("spentNanocredits"),
          "settings.budgets must not query spentNanocredits",
        );
        assert(
          !budgetsBlock.includes("standing"),
          "settings.budgets must not query standing",
        );
        return Response.json({
          data: {
            settings: {
              viewer: {
                subject: "admin-1",
                displayName: "Alice Admin",
                timeZone: "Asia/Tokyo",
                locale: "en",
              },
              tenant: {
                name: "acme",
                label: "Acme",
                defaultTimeZone: "UTC",
              },
              nodes: [
                {
                  name: "node-default",
                  label: "Default",
                  isDefault: true,
                  defaultTimeZone: "UTC",
                },
                {
                  name: "node-eng",
                  label: "Engineering",
                  isDefault: false,
                  defaultTimeZone: "UTC",
                },
              ],
              budgets: [],
            },
            people: {
              members: [
                {
                  subject: "admin-1",
                  displayName: "Alice Admin",
                  avatarUrl: null,
                  nodeRoles: { "node-default": "admin", "node-eng": "admin" },
                  isTenantAdministrator: true,
                },
              ],
              agents: [
                {
                  node: "node-default",
                  id: "agent-1",
                  version: "1.0.0",
                  name: { en: "Worker Agent" },
                  description: null,
                },
              ],
            },
            decisions: { items: [], total: 0, limit: 200, offset: 0 },
            tasks: { items: [], total: 0, limit: 200, offset: 0 },
            duties: { items: [], total: 0, limit: 200, offset: 0 },
            spend: { items: [], total: 0, limit: 200, offset: 0 },
          },
        });
      }
      if (body.query.includes("CollectionRecords")) {
        assert(
          !body.query.includes("runId"),
          "RECORDS_QUERY must not select runId",
        );
        assert(
          !body.query.includes("scriptToolVersion"),
          "RECORDS_QUERY must not select scriptToolVersion",
        );
        if (vars.collectionName === "kgi" && vars.node === "node-default") {
          return Response.json({
            data: {
              records: {
                records: existingTenantKgis,
                total: 3,
                limit: 200,
                offset: 0,
              },
            },
          });
        }
        return Response.json({
          data: { records: { records: [], total: 0, limit: 200, offset: 0 } },
        });
      }
      if (body.query.includes("RecordVersions")) {
        return Response.json({
          data: {
            recordVersions: [
              {
                version: 1,
                provenance: {
                  changedBy: "admin-1",
                  changedAt: "2026-12-01T00:00:00Z",
                  runId: null,
                  appVersionId: null,
                  scriptToolVersion: null,
                  causeEventId: null,
                },
              },
            ],
          },
        });
      }
      if (body.query.includes("insertRecord")) {
        mutations.push({ query: body.query, variables: vars });
        return Response.json({
          data: {
            insertRecord: {
              record: {
                id: "new-rec",
                collectionId: "c-1",
                version: 1,
                data: vars.data,
                createdBy: "admin-1",
                createdAt: NOW.toISOString(),
                updatedBy: "admin-1",
                updatedAt: NOW.toISOString(),
              },
              version: 1,
              changedFields: [],
            },
          },
        });
      }
      return Response.json({ data: {} });
    };

    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mockFetch,
      now: () => NOW,
    });

    // Missing viewer token -> 401
    const unauth = await handler(new Request("http://app.local/view"));
    assertEquals(unauth.status, 401);

    // Over-limit 4th Tenant KGI -> 422 refused
    const form = new FormData();
    form.set("scope", "tenant");
    form.set("name", "Fourth KGI");
    form.set("unit", "tasks");
    form.set("direction", "higher_is_better");
    form.set("target", "50");
    form.set("period", "month");
    form.set("aggregation", "sum");
    form.set("measurement_method", "certified_script");
    const overLimit = await handler(
      new Request("http://app.local/kgis", {
        method: "POST",
        headers: { "x-aidash-viewer-token": "vt-secret" },
        body: form,
      }),
    );
    assertEquals(overLimit.status, 422);
    const overHtml = await overLimit.text();
    assert(overHtml.includes("Limit reached"));
    assert(!overHtml.includes("vt-secret"));
    assertEquals(mutations.length, 0);

    // Follow Record saves to Tenant's default Node
    const followForm = new FormData();
    followForm.set("mode", "all_followed");
    followForm.set("batch_minutes", "60");
    const followRes = await handler(
      new Request("http://app.local/follows", {
        method: "POST",
        headers: { "x-aidash-viewer-token": "vt-secret" },
        body: followForm,
      }),
    );
    assertEquals(followRes.status, 200);
    assertEquals(mutations.length, 1);
    assertEquals(mutations[0].variables.node, "node-default");
    assertEquals(mutations[0].variables.collectionName, "follow");
  },
);

Deno.test(
  "HTTP handler adapts static #1866/#1658 GraphQL schema and enforces recordVersions provenance",
  async () => {
    const versionCalls: string[] = [];
    const mockFetch: typeof globalThis.fetch = async (_input, init) => {
      const body = JSON.parse(String(init?.body ?? "{}")) as {
        query: string;
        variables?: Record<string, unknown>;
      };
      const vars = body.variables ?? {};
      if (body.query.includes("placementSettings")) {
        return Response.json({
          data: {
            placementSettings: {
              placementId: "p-tenant-reports",
              node: null,
              name: "Reports",
              settings: {},
            },
          },
        });
      }
      if (body.query.includes("ReportsContext")) {
        return Response.json({
          data: {
            settings: {
              viewer: {
                subject: "admin-1",
                displayName: null,
                timeZone: "Asia/Tokyo",
                locale: "en",
              },
              tenant: {
                name: "acme",
                label: "Acme Tenant",
                defaultTimeZone: "UTC",
              },
              nodes: [
                {
                  name: "node-eng",
                  label: "Engineering",
                  isDefault: false,
                  defaultTimeZone: "UTC",
                },
                {
                  name: "node-default",
                  label: "Default",
                  isDefault: true,
                  defaultTimeZone: "UTC",
                },
              ],
              budgets: [
                {
                  id: "b-tenant",
                  scopeKind: "tenant",
                  scopeRef: "acme",
                  period: "monthly",
                  softLimitNanocredits: 120_000_000_000,
                  hardLimitNanocredits: 200_000_000_000,
                  standing: "soft",
                },
              ],
            },
            people: {
              members: [
                {
                  subject: "admin-1",
                  displayName: "Alice Admin",
                  avatarUrl: null,
                  nodeRoles: { "node-default": "admin", "node-eng": "admin" },
                  isTenantAdministrator: true,
                },
              ],
              agents: [
                {
                  node: "node-eng",
                  id: "agent-1",
                  version: "1.0.0",
                  name: { en: "Worker Agent" },
                  description: { en: "Runs duties" },
                },
              ],
            },
            decisions: {
              items: [
                {
                  id: "dec-1",
                  kind: "human_request",
                  node: "node-eng",
                  cardThreadId: "thread-9",
                  cardNumber: 42,
                  waitingSince: "2026-12-16T11:00:00Z",
                  waitingSeconds: 3600,
                  link: "/collaboration?channel=thread-9",
                },
                {
                  id: "dec-global",
                  kind: "tool_call_approval",
                  node: null,
                  cardThreadId: null,
                  cardNumber: null,
                  waitingSince: "2026-12-16T11:30:00Z",
                  waitingSeconds: 1800,
                  link: "/trust?approval=dec-global",
                },
              ],
              total: 2,
              limit: 200,
              offset: 0,
            },
            tasks: {
              items: [
                {
                  id: "task-stuck",
                  threadId: "thread-1",
                  node: "node-eng",
                  threadTitle: "Stuck card",
                  cardNumber: 10,
                  parentId: null,
                  title: "<img src=x onerror=alert(1)>",
                  status: "BLOCKED",
                  kanbanColumn: "stuck",
                  assignedAgent: "agent-1",
                  createdBy: "admin-1",
                  startedByDuty: "duty-fail",
                  deadline: null,
                  createdAt: "2026-12-10T00:00:00Z",
                  updatedAt: "2026-12-16T01:00:00Z",
                },
                {
                  id: "task-done-1",
                  threadId: "thread-2",
                  node: "node-eng",
                  threadTitle: "Done card",
                  cardNumber: 11,
                  parentId: null,
                  title: "Shipped task",
                  status: "COMPLETED",
                  kanbanColumn: "ended",
                  assignedAgent: "agent-1",
                  createdBy: "admin-1",
                  startedByDuty: "duty-ok",
                  deadline: null,
                  createdAt: "2026-12-10T00:00:00Z",
                  updatedAt: "2026-12-15T01:00:00Z",
                },
              ],
              total: 2,
              limit: 200,
              offset: 0,
            },
            duties: {
              items: [
                {
                  id: "duty-ok",
                  node: "node-eng",
                  threadId: "thread-duty-ok",
                  name: "Healthy Duty",
                  enabled: true,
                  halt: null,
                  requester: "admin-1",
                  triggers: [],
                  firings: [],
                },
                {
                  id: "duty-fail",
                  node: "node-eng",
                  threadId: "thread-duty-fail",
                  name: "Failing Duty",
                  enabled: false,
                  halt: "failures",
                  requester: "admin-1",
                  triggers: [],
                  firings: [],
                },
                {
                  id: "duty-paused",
                  node: "node-eng",
                  threadId: "thread-duty-paused",
                  name: "Paused Duty",
                  enabled: false,
                  halt: "paused",
                  requester: "admin-1",
                  triggers: [],
                  firings: [],
                },
              ],
              total: 3,
              limit: 200,
              offset: 0,
            },
            spend: {
              items: [
                {
                  id: "b-tenant",
                  scopeKind: "tenant",
                  scopeRef: "acme",
                  period: "monthly",
                  softLimitNanocredits: 120_000_000_000,
                  hardLimitNanocredits: 200_000_000_000,
                  spentNanocredits: 150_000_000_000,
                  unpricedCalls: 0,
                  standing: "soft",
                  windowStart: "2026-12-01T00:00:00Z",
                  nextReset: "2027-01-01T00:00:00Z",
                },
                {
                  id: "b-duty",
                  scopeKind: "duty",
                  scopeRef: "duty-ok",
                  period: "monthly",
                  softLimitNanocredits: null,
                  hardLimitNanocredits: null,
                  spentNanocredits: 42_000_000_000,
                  unpricedCalls: 0,
                  standing: "hard",
                  windowStart: "2026-12-01T00:00:00Z",
                  nextReset: "2027-01-01T00:00:00Z",
                },
                {
                  id: "b-person",
                  scopeKind: "person",
                  scopeRef: "admin-1",
                  period: "monthly",
                  softLimitNanocredits: null,
                  hardLimitNanocredits: 100_000_000_000,
                  spentNanocredits: 10_000_000_000,
                  unpricedCalls: 0,
                  standing: "under",
                  windowStart: "2026-12-01T00:00:00Z",
                  nextReset: "2027-01-01T00:00:00Z",
                },
              ],
              total: 3,
              limit: 200,
              offset: 0,
            },
          },
        });
      }
      if (body.query.includes("CollectionRecords")) {
        if (vars.collectionName === "kgi" && vars.node === "node-default") {
          return Response.json({
            data: {
              records: {
                records: [
                  {
                    id: "kgi-1",
                    collectionId: "c-kgi",
                    version: 1,
                    data: {
                      scope: "tenant",
                      name: "Shipped PRs",
                      unit: "tasks",
                      direction: "higher_is_better",
                      target: 100,
                      period: "month",
                      aggregation: "sum",
                      timeZone: "Asia/Tokyo",
                      measurementMethod: "certified_script",
                      status: "active",
                    },
                    createdBy: "admin-1",
                    createdAt: "2026-12-01T00:00:00Z",
                    updatedBy: "admin-1",
                    updatedAt: "2026-12-01T00:00:00Z",
                  },
                  {
                    id: "kgi-run-proposed",
                    collectionId: "c-kgi",
                    version: 1,
                    data: {
                      scope: "tenant",
                      name: "Model Proposed KGI",
                      unit: "tasks",
                      direction: "higher_is_better",
                      target: 50,
                      period: "month",
                      aggregation: "sum",
                      timeZone: "UTC",
                      measurementMethod: "certified_script",
                      status: "active",
                    },
                    createdBy: "admin-1",
                    createdAt: "2026-12-01T00:00:00Z",
                    updatedBy: "admin-1",
                    updatedAt: "2026-12-01T00:00:00Z",
                  },
                ],
                total: 2,
                limit: 200,
                offset: 0,
              },
            },
          });
        }
        if (
          vars.collectionName === "measurement" &&
          vars.node === "node-default"
        ) {
          return Response.json({
            data: {
              records: {
                records: [
                  {
                    id: "m-script",
                    collectionId: "c-meas",
                    version: 1,
                    data: {
                      indicatorId: "kgi-1",
                      value: 40,
                      unit: "tasks",
                      status: "ok",
                      measuredAt: "2026-12-10T03:00:00Z",
                    },
                    createdBy: "admin-1",
                    createdAt: "2026-12-10T03:00:00Z",
                    updatedBy: "admin-1",
                    updatedAt: "2026-12-10T03:00:00Z",
                  },
                  {
                    id: "m-spoof",
                    collectionId: "c-meas",
                    version: 1,
                    data: {
                      indicatorId: "kgi-1",
                      value: 999,
                      unit: "tasks",
                      status: "ok",
                      measuredAt: "2026-12-11T03:00:00Z",
                      source_kind: "script_tool",
                      script_tool_version: "fake@1.0.0",
                    },
                    createdBy: "admin-1",
                    createdAt: "2026-12-11T03:00:00Z",
                    updatedBy: "admin-1",
                    updatedAt: "2026-12-11T03:00:00Z",
                  },
                ],
                total: 2,
                limit: 200,
                offset: 0,
              },
            },
          });
        }
        return Response.json({
          data: { records: { records: [], total: 0, limit: 200, offset: 0 } },
        });
      }
      if (body.query.includes("RecordVersions")) {
        const recordId = String(vars.recordId ?? "");
        versionCalls.push(recordId);
        if (recordId === "m-script") {
          return Response.json({
            data: {
              recordVersions: [
                {
                  version: 1,
                  provenance: {
                    changedBy: "admin-1",
                    changedAt: "2026-12-10T03:00:00Z",
                    runId: "run-meas",
                    appVersionId: null,
                    scriptToolVersion:
                      "aidash.reports.measure-throughput@1.0.0",
                    causeEventId: null,
                  },
                },
              ],
            },
          });
        }
        if (recordId === "m-spoof" || recordId === "kgi-run-proposed") {
          return Response.json({
            data: {
              recordVersions: [
                {
                  version: 1,
                  provenance: {
                    changedBy: "admin-1",
                    changedAt: "2026-12-11T03:00:00Z",
                    runId: "run-llm",
                    appVersionId: null,
                    scriptToolVersion: null,
                    causeEventId: null,
                  },
                },
              ],
            },
          });
        }
        return Response.json({
          data: {
            recordVersions: [
              {
                version: 1,
                provenance: {
                  changedBy: "admin-1",
                  changedAt: "2026-12-01T00:00:00Z",
                  runId: null,
                  appVersionId: null,
                  scriptToolVersion: null,
                  causeEventId: null,
                },
              },
            ],
          },
        });
      }
      return Response.json({ data: {} });
    };

    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mockFetch,
      now: () => NOW,
    });
    const res = await handler(
      new Request("http://app.local/view", {
        headers: { "x-aidash-viewer-token": "vt-live" },
      }),
    );
    assertEquals(res.status, 200);
    const html = await res.text();

    // Tenant label, defaultNode from nodes[].isDefault, and Asia/Tokyo TZ
    assert(html.includes("Acme Tenant"), "expected tenant label");
    assert(
      html.includes(
        'data-open-id="reports.follow" data-open-node="node-default"',
      ),
      "expected defaultNode from isDefault flag",
    );
    assert(html.includes("TZ: Asia/Tokyo"), "expected viewer time zone");

    // Decisions mapped from cardThreadId / cardNumber / waitingSeconds / null node fallback
    assert(html.includes("human_request #42"), "expected decision card number");
    assert(html.includes('data-open-id="thread-9"'), "expected cardThreadId");
    assert(html.includes("tool_call_approval"), "expected global decision");

    // XSS escaping on task title & stuck task shown
    assert(!html.includes("<img src=x onerror=alert(1)>"));
    assert(html.includes("&lt;img src=x onerror=alert(1)&gt;"));

    // Duty halt mapping: "failures" reported as stopped; "paused" not mislabeled as failure
    assert(html.includes("Stopped Duty: Failing Duty"));
    assert(html.includes("repeated time-trigger failure"));
    assert(!html.includes("Stopped Duty: Paused Duty"));

    // Hard Limit detected from standing === "hard" even when hardLimitNanocredits is null
    assert(html.includes("Hard Limit reached: Healthy Duty"));
    assert(
      html.includes("Hard Limit reached"),
      "expected Hard Limit status badge",
    );
    // Tenant spend total uses tenant tier (150 USD), not double-counted sum (202 USD)
    assert(html.includes(">150 <small>USD</small>"));
    assert(
      html.includes(">42 USD</td>"),
      "expected duty spend converted from nanocredits",
    );
    assert(
      html.includes(">self</td>"),
      "expected person budget mapped to self",
    );

    // recordVersions provenance enforced: script tool counted (40), spoofed Run excluded (999), Run KGI proposed
    assert(versionCalls.includes("m-script"));
    assert(versionCalls.includes("m-spoof"));
    assert(versionCalls.includes("kgi-run-proposed"));
    assert(html.includes(">40 <small>tasks</small>"));
    assert(html.includes("1 model value excluded"));
    assert(!html.includes(">1039 <small>tasks</small>"));
    assert(html.includes("Model Proposed KGI"));
    assert(html.includes("Proposed KGIs"));
  },
);

Deno.test(
  "resolvePeriodBounds computes week/month/quarter bounds in non-UTC time zones",
  () => {
    // 2026-11-30T16:00:00Z is 2026-12-01 01:00:00 Tuesday in Asia/Tokyo (UTC+9).
    const tokyoDecStart = new Date("2026-11-30T16:00:00Z");

    const month = resolvePeriodBounds(
      "month",
      tokyoDecStart,
      null,
      null,
      "Asia/Tokyo",
    );
    assertEquals(month.start?.toISOString(), "2026-11-30T15:00:00.000Z");
    assertEquals(month.end?.toISOString(), "2026-12-31T15:00:00.000Z");

    const week = resolvePeriodBounds(
      "week",
      tokyoDecStart,
      null,
      null,
      "Asia/Tokyo",
    );
    // Monday 2026-11-30 00:00 JST .. Monday 2026-12-07 00:00 JST
    assertEquals(week.start?.toISOString(), "2026-11-29T15:00:00.000Z");
    assertEquals(week.end?.toISOString(), "2026-12-06T15:00:00.000Z");

    const quarter = resolvePeriodBounds(
      "quarter",
      tokyoDecStart,
      null,
      null,
      "Asia/Tokyo",
    );
    // Q4: 2026-10-01 00:00 JST .. 2027-01-01 00:00 JST
    assertEquals(quarter.start?.toISOString(), "2026-09-30T15:00:00.000Z");
    assertEquals(quarter.end?.toISOString(), "2026-12-31T15:00:00.000Z");

    // In UTC, the same instant is still November 2026.
    const utcMonth = resolvePeriodBounds(
      "month",
      tokyoDecStart,
      null,
      null,
      "UTC",
    );
    assertEquals(utcMonth.start?.toISOString(), "2026-11-01T00:00:00.000Z");
    assertEquals(utcMonth.end?.toISOString(), "2026-12-01T00:00:00.000Z");

    // America/New_York across DST spring-forward (2026-03-08 EST -> EDT).
    const nyMarch = new Date("2026-03-10T03:00:00Z"); // 2026-03-09 23:00 EDT
    const nyWeek = resolvePeriodBounds(
      "week",
      nyMarch,
      null,
      null,
      "America/New_York",
    );
    assertEquals(nyWeek.start?.toISOString(), "2026-03-09T04:00:00.000Z");
    assertEquals(nyWeek.end?.toISOString(), "2026-03-16T04:00:00.000Z");

    // Measurements at exact month boundary in Asia/Tokyo fall into December, not November.
    const peopleById = new Map(PEOPLE.map((p) => [p.id, p]));
    const novAgg = aggregateMeasurements({
      indicatorId: "kgi-jst",
      indicatorKind: "kgi",
      aggregation: "sum",
      period: "month",
      timeZone: "Asia/Tokyo",
      now: new Date("2026-11-30T14:59:59Z"), // 2026-11-30 23:59:59 JST
      measurements: [
        makeMeasurement("m-nov", "node-default", "kgi-jst", 10, {
          dataOverrides: { measuredAt: "2026-11-30T14:30:00Z" },
        }),
        makeMeasurement("m-dec", "node-default", "kgi-jst", 25, {
          dataOverrides: { measuredAt: "2026-11-30T15:00:00Z" },
        }),
      ],
      peopleById,
    });
    assertEquals(novAgg.currentValue, 10);

    const decAgg = aggregateMeasurements({
      indicatorId: "kgi-jst",
      indicatorKind: "kgi",
      aggregation: "sum",
      period: "month",
      timeZone: "Asia/Tokyo",
      now: tokyoDecStart,
      measurements: [
        makeMeasurement("m-nov", "node-default", "kgi-jst", 10, {
          dataOverrides: { measuredAt: "2026-11-30T14:30:00Z" },
        }),
        makeMeasurement("m-dec", "node-default", "kgi-jst", 25, {
          dataOverrides: { measuredAt: "2026-11-30T15:00:00Z" },
        }),
      ],
      peopleById,
    });
    assertEquals(decAgg.currentValue, 25);
  },
);

Deno.test(
  "aggregateMeasurements compares latestFailedAt by timestamp and fails closed on unknown KPI writers",
  () => {
    const peopleById = new Map(PEOPLE.map((p) => [p.id, p]));
    const agg = aggregateMeasurements({
      indicatorId: "kgi-1",
      indicatorKind: "kgi",
      aggregation: "sum",
      period: "month",
      timeZone: "UTC",
      now: NOW,
      measurements: [
        // 2026-12-10T10:00:00+09:00 is 01:00Z (lexicographically greater than 02:00Z, chronologically earlier!)
        makeMeasurement("m-fail-earlier", "node-default", "kgi-1", null, {
          dataOverrides: {
            status: "failed",
            measuredAt: "2026-12-10T10:00:00+09:00",
            error: "earlier failure",
          },
        }),
        makeMeasurement("m-fail-later", "node-default", "kgi-1", null, {
          dataOverrides: {
            status: "failed",
            measuredAt: "2026-12-10T02:00:00Z",
            error: "later failure",
          },
        }),
      ],
      peopleById,
    });
    assertEquals(agg.latestFailedAt, "2026-12-10T02:00:00Z");
    assertEquals(agg.latestFailedError, "later failure");

    const kpiAgg = aggregateMeasurements({
      indicatorId: "kpi-1",
      indicatorKind: "kpi",
      aggregation: "sum",
      period: "month",
      timeZone: "UTC",
      now: NOW,
      measurements: [
        makeMeasurement("m-unknown", "node-eng", "kpi-1", 7, {
          createdBy: "admin-1",
          provenance: {
            writerKind: "unknown",
            writerId: "admin-1",
            runId: null,
            scriptToolVersion: null,
          },
        }),
      ],
      peopleById,
    });
    assertEquals(kpiAgg.currentValue, 7);
    assertEquals(kpiAgg.selfReportedCount, 1);
  },
);

Deno.test(
  "evaluateCertification fails closed when writer is absent and supports KGI measurement certification",
  () => {
    const peopleById = new Map(PEOPLE.map((p) => [p.id, p]));
    const kpi = makeKpi("kpi-1", "node-eng", "kgi-1", "duty-1");

    // Absent writer spoofing certifierRole: "tenant_admin" MUST fail closed.
    const spoofedCert = evaluateCertification({
      kpi,
      certifications: [
        {
          id: "cert-ghost",
          node: "node-eng",
          version: 1,
          createdBy: "ghost-user",
          createdAt: "2026-12-02T00:00:00Z",
          updatedBy: "ghost-user",
          updatedAt: "2026-12-02T00:00:00Z",
          data: {
            targetKind: "kpi",
            kpiId: "kpi-1",
            certifiedVersion: 1,
            certifiedBy: "admin-1",
            certifiedAt: "2026-12-02T00:00:00Z",
            certifierRole: "tenant_admin",
            snapshot: {
              unit: "tasks",
              direction: "higher_is_better",
              period: "month",
              aggregation: "sum",
              kgiId: "kgi-1",
              measurementMethod: "certified_script",
              scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
            },
          },
        },
      ],
      peopleById,
    });
    assertEquals(spoofedCert.state, "uncertified");

    // KGI measurement certification: explicit cert, node-admin rejected for tenant KGI, target-only preserved, marketplace auto-certified.
    const tenantKgi = makeKgi("kgi-t", "node-default", "admin-1", {
      scope: "tenant",
      scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
    });
    const nodeAdminRejected = evaluateKgiCertification({
      kgi: tenantKgi,
      certifications: [
        {
          id: "cert-kgi-node-admin",
          node: "node-default",
          version: 1,
          createdBy: "node-admin-1",
          createdAt: "2026-12-02T00:00:00Z",
          updatedBy: "node-admin-1",
          updatedAt: "2026-12-02T00:00:00Z",
          data: {
            targetKind: "kgi",
            kgiId: "kgi-t",
            certifiedVersion: 1,
            certifiedBy: "node-admin-1",
            certifiedAt: "2026-12-02T00:00:00Z",
            certifierRole: "node_admin",
            snapshot: {
              unit: "tasks",
              direction: "higher_is_better",
              period: "month",
              aggregation: "sum",
              measurementMethod: "certified_script",
              scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
            },
          },
        },
      ],
      peopleById,
    });
    assertEquals(nodeAdminRejected.state, "uncertified");

    const kgiTargetEdited = {
      ...tenantKgi,
      version: 2,
      data: { ...tenantKgi.data, target: 200 },
    };
    const kgiCert = evaluateKgiCertification({
      kgi: kgiTargetEdited,
      certifications: [
        {
          id: "cert-kgi-admin",
          node: "node-default",
          version: 1,
          createdBy: "admin-1",
          createdAt: "2026-12-02T00:00:00Z",
          updatedBy: "admin-1",
          updatedAt: "2026-12-02T00:00:00Z",
          provenance: { writerKind: "person", writerId: "admin-1" },
          data: {
            targetKind: "kgi",
            kgiId: "kgi-t",
            certifiedVersion: 1,
            certifiedBy: "admin-1",
            certifiedAt: "2026-12-02T00:00:00Z",
            certifierRole: "tenant_admin",
            snapshot: {
              unit: "tasks",
              direction: "higher_is_better",
              period: "month",
              aggregation: "sum",
              measurementMethod: "certified_script",
              scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
            },
          },
        },
      ],
      peopleById,
    });
    assertEquals(kgiCert.state, "certified");
    assertEquals(kgiCert.certifiedVersion, 1);

    const kgiScriptChanged = {
      ...tenantKgi,
      version: 2,
      data: {
        ...tenantKgi.data,
        scriptToolVersion: "aidash.reports.measure-throughput@2.0.0",
      },
    };
    const kgiLapsed = evaluateKgiCertification({
      kgi: kgiScriptChanged,
      certifications: [
        {
          id: "cert-kgi-admin",
          node: "node-default",
          version: 1,
          createdBy: "admin-1",
          createdAt: "2026-12-02T00:00:00Z",
          updatedBy: "admin-1",
          updatedAt: "2026-12-02T00:00:00Z",
          provenance: { writerKind: "person", writerId: "admin-1" },
          data: {
            targetKind: "kgi",
            kgiId: "kgi-t",
            certifiedVersion: 1,
            certifiedBy: "admin-1",
            certifiedAt: "2026-12-02T00:00:00Z",
            certifierRole: "tenant_admin",
            snapshot: {
              unit: "tasks",
              direction: "higher_is_better",
              period: "month",
              aggregation: "sum",
              measurementMethod: "certified_script",
              scriptToolVersion: "aidash.reports.measure-throughput@1.0.0",
            },
          },
        },
      ],
      peopleById,
    });
    assertEquals(kgiLapsed.state, "invalidated");

    const marketplaceKgi = makeKgi("kgi-mp", "node-default", "admin-1", {
      scope: "tenant",
      measurementMethod: "marketplace_measurement",
      marketplaceVersion: "1.0.0",
    });
    const mpCert = evaluateKgiCertification({
      kgi: marketplaceKgi,
      certifications: [],
      peopleById,
    });
    assertEquals(mpCert.state, "certified");
    assert(mpCert.label.includes("marketplace"));
  },
);

Deno.test(
  "HTTP handler sends Bearer auth, fails closed without provenance, paginates, syncs retention, checks readableNodes, and computes previousSnapshot",
  async () => {
    const authChecks: Array<{ auth: string | null; legacy: boolean }> = [];
    const offsetsSeen: number[] = [];
    const retentionMutations: Array<Record<string, unknown>> = [];
    let collectionRetentionDays = 395;

    const mockFetch: typeof globalThis.fetch = async (_input, init) => {
      const headers = new Headers(init?.headers);
      authChecks.push({
        auth: headers.get("authorization"),
        legacy: headers.has("x-aidash-viewer-token"),
      });
      const body = JSON.parse(String(init?.body ?? "{}")) as {
        query: string;
        variables?: Record<string, unknown>;
      };
      const vars = body.variables ?? {};

      if (body.query.includes("placementSettings")) {
        return Response.json({
          data: {
            placementSettings: {
              placementId: "p-reports",
              node: "node-default",
              name: "Reports",
              settings: {
                measurement_retention_months: 6,
              },
            },
          },
        });
      }
      if (body.query.includes("ReportsContext")) {
        return Response.json({
          data: {
            settings: {
              viewer: {
                subject: "admin-1",
                displayName: "Alice Admin",
                timeZone: "Asia/Tokyo",
                locale: "en",
              },
              tenant: {
                name: "acme",
                label: "Acme",
                defaultTimeZone: "Asia/Tokyo",
              },
              nodes: [
                {
                  name: "node-default",
                  label: "Default",
                  isDefault: true,
                  defaultTimeZone: "Asia/Tokyo",
                },
              ],
              budgets: [],
            },
            people: {
              members: [
                {
                  subject: "admin-1",
                  displayName: "Alice Admin",
                  avatarUrl: null,
                  nodeRoles: { "node-default": "admin" },
                  isTenantAdministrator: true,
                },
              ],
              agents: [],
            },
            decisions: { items: [], total: 0, limit: 200, offset: 0 },
            tasks: { items: [], total: 0, limit: 200, offset: 0 },
            duties: { items: [], total: 0, limit: 200, offset: 0 },
            spend: { items: [], total: 0, limit: 200, offset: 0 },
          },
        });
      }
      if (body.query.includes("CollectionRecords")) {
        if (vars.collectionName === "kgi") {
          return Response.json({
            data: {
              records: {
                records: [
                  {
                    id: "kgi-1",
                    collectionId: "c-kgi",
                    version: 1,
                    data: {
                      scope: "tenant",
                      name: "Monthly Output",
                      unit: "tasks",
                      direction: "higher_is_better",
                      target: 100,
                      period: "month",
                      aggregation: "sum",
                      timeZone: "Asia/Tokyo",
                      measurementMethod: "certified_script",
                      status: "active",
                    },
                    createdBy: "admin-1",
                    createdAt: "2026-11-01T00:00:00Z",
                    updatedBy: "admin-1",
                    updatedAt: "2026-11-01T00:00:00Z",
                  },
                ],
                total: 1,
                limit: 200,
                offset: 0,
              },
            },
          });
        }
        if (vars.collectionName === "measurement") {
          const offset = Number(vars.offset ?? 0);
          offsetsSeen.push(offset);
          if (offset === 0) {
            return Response.json({
              data: {
                records: {
                  records: [
                    // Prior period (November 2026 JST) -> 15
                    {
                      id: "m-prev",
                      collectionId: "c-meas",
                      version: 1,
                      data: {
                        indicatorId: "kgi-1",
                        value: 15,
                        unit: "tasks",
                        status: "ok",
                        measuredAt: "2026-11-30T14:00:00Z",
                      },
                      createdBy: "admin-1",
                      createdAt: "2026-11-30T14:00:00Z",
                      updatedBy: "admin-1",
                      updatedAt: "2026-11-30T14:00:00Z",
                    },
                    // Deleted row still counts toward fetched offset/total.
                    {
                      id: "m-deleted",
                      collectionId: "c-meas",
                      version: 1,
                      data: { indicatorId: "kgi-1", value: 500 },
                      createdBy: "admin-1",
                      createdAt: "2026-12-02T00:00:00Z",
                      updatedBy: "admin-1",
                      updatedAt: "2026-12-02T00:00:00Z",
                      deletedAt: "2026-12-03T00:00:00Z",
                    },
                  ],
                  total: 4,
                  limit: 2,
                  offset: 0,
                },
              },
            });
          }
          if (offset === 2) {
            return Response.json({
              data: {
                records: {
                  records: [
                    // Current period (December 2026 JST) -> 40
                    {
                      id: "m-curr",
                      collectionId: "c-meas",
                      version: 1,
                      data: {
                        indicatorId: "kgi-1",
                        value: 40,
                        unit: "tasks",
                        status: "ok",
                        measuredAt: "2026-11-30T15:00:00Z",
                      },
                      createdBy: "admin-1",
                      createdAt: "2026-11-30T15:00:00Z",
                      updatedBy: "admin-1",
                      updatedAt: "2026-11-30T15:00:00Z",
                    },
                    // Lacks recordVersions provenance but claims script_tool in data -> MUST FAIL CLOSED!
                    {
                      id: "m-no-prov",
                      collectionId: "c-meas",
                      version: 1,
                      data: {
                        indicatorId: "kgi-1",
                        value: 777,
                        unit: "tasks",
                        status: "ok",
                        measuredAt: "2026-12-05T00:00:00Z",
                        source_kind: "script_tool",
                        script_tool_version: "fake@1.0.0",
                      },
                      createdBy: "admin-1",
                      createdAt: "2026-12-05T00:00:00Z",
                      updatedBy: "admin-1",
                      updatedAt: "2026-12-05T00:00:00Z",
                    },
                  ],
                  total: 4,
                  limit: 2,
                  offset: 2,
                },
              },
            });
          }
          return Response.json({
            data: {
              records: { records: [], total: 4, limit: 2, offset },
            },
          });
        }
        return Response.json({
          data: { records: { records: [], total: 0, limit: 200, offset: 0 } },
        });
      }
      if (body.query.includes("RecordVersions")) {
        const recordId = String(vars.recordId ?? "");
        if (recordId === "m-no-prov") {
          return Response.json({ data: { recordVersions: [] } });
        }
        if (recordId === "m-prev" || recordId === "m-curr") {
          return Response.json({
            data: {
              recordVersions: [
                {
                  version: 1,
                  provenance: {
                    changedBy: "admin-1",
                    changedAt: "2026-12-01T00:00:00Z",
                    runId: "run-meas",
                    appVersionId: null,
                    scriptToolVersion:
                      "aidash.reports.measure-throughput@1.0.0",
                    causeEventId: null,
                  },
                },
              ],
            },
          });
        }
        return Response.json({
          data: {
            recordVersions: [
              {
                version: 1,
                provenance: {
                  changedBy: "admin-1",
                  changedAt: "2026-11-01T00:00:00Z",
                  runId: null,
                  appVersionId: null,
                  scriptToolVersion: null,
                  causeEventId: null,
                },
              },
            ],
          },
        });
      }
      if (body.query.includes("CollectionMeta")) {
        return Response.json({
          data: {
            collection: {
              id: "c-meas",
              name: "measurement",
              retentionDays: collectionRetentionDays,
            },
          },
        });
      }
      if (body.query.includes("UpdateCollectionRetention")) {
        retentionMutations.push(vars);
        collectionRetentionDays = Number(vars.retentionDays);
        return Response.json({
          data: {
            updateCollectionRetention: {
              id: "c-meas",
              name: "measurement",
              retentionDays: collectionRetentionDays,
            },
          },
        });
      }
      return Response.json({ data: {} });
    };

    const handler = createHandler({
      apiUrl: "http://api.aidash.internal/",
      fetch: mockFetch,
      now: () => NOW,
    });

    // GET /view checks Bearer header, pagination, fail-closed provenance, previousSnapshot delta, drift banner
    const viewRes = await handler(
      new Request("http://app.local/view", {
        headers: { "x-aidash-viewer-token": "vt-bearer-test" },
      }),
    );
    assertEquals(viewRes.status, 200);
    const viewHtml = await viewRes.text();

    assert(authChecks.length > 0);
    for (const check of authChecks) {
      assertEquals(check.auth, "Bearer vt-bearer-test");
      assertEquals(check.legacy, false);
    }
    assertEquals(offsetsSeen, [0, 2]);
    // Current Dec JST = 40 (777 unattributed excluded!), previous Nov JST = 15 -> Δ +25
    assert(viewHtml.includes(">40 <small>tasks</small>"));
    assert(viewHtml.includes("Δ +25"));
    assert(viewHtml.includes("1 model value excluded"));
    assert(!viewHtml.includes("817"));
    assert(viewHtml.includes("Apply retention (183 d)"));

    // POST /retention/sync calls updateCollectionRetention with retentionMonthsToDays(6) === 183
    const syncRes = await handler(
      new Request("http://app.local/retention/sync", {
        method: "POST",
        headers: { "x-aidash-viewer-token": "vt-bearer-test" },
      }),
    );
    assertEquals(syncRes.status, 200);
    assertEquals(retentionMutations.length, 1);
    assertEquals(retentionMutations[0], {
      node: "node-default",
      name: "measurement",
      retentionDays: retentionMonthsToDays(6),
    });

    // Second sync is a no-op once retentionDays matches desiredDays
    const syncAgain = await handler(
      new Request("http://app.local/retention/sync", {
        method: "POST",
        headers: { "x-aidash-viewer-token": "vt-bearer-test" },
      }),
    );
    assertEquals(syncAgain.status, 200);
    assertEquals(retentionMutations.length, 1);

    // Defensive readableNodes check on POST /kpis and POST /measurements -> 403
    const badKpiForm = new FormData();
    badKpiForm.set("node", "node-secret");
    badKpiForm.set("kgi_id", "kgi-1");
    badKpiForm.set("duty_id", "duty-1");
    badKpiForm.set("name", "Forbidden KPI");
    badKpiForm.set("target", "10");
    const badKpiRes = await handler(
      new Request("http://app.local/kpis", {
        method: "POST",
        headers: { "x-aidash-viewer-token": "vt-bearer-test" },
        body: badKpiForm,
      }),
    );
    assertEquals(badKpiRes.status, 403);

    const badMeasForm = new FormData();
    badMeasForm.set("indicator_ref", "node-secret|kgi-1");
    badMeasForm.set("value", "5");
    const badMeasRes = await handler(
      new Request("http://app.local/measurements", {
        method: "POST",
        headers: { "x-aidash-viewer-token": "vt-bearer-test" },
        body: badMeasForm,
      }),
    );
    assertEquals(badMeasRes.status, 403);
  },
);
