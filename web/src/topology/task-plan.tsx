import { foldVerification } from "../scratch-settings";
import { FoldPolicy } from "./fold-policy";
import { useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { FormEvent, ReactElement, RefCallback } from "react";
import { useI18n } from "../ui";
import { sendRequest, type TaskPlanSnapshot } from "./api";
import { TopologyPicture } from "./picture";
import { PlaybookPlanPanel } from "./playbook-plan-panel";
import { SaveDraft } from "./saved";

import {
  isPlanUnconfirmed,
  planControlPermissions,
  planDisplayState,
} from "./task-plan-model";

import {
  DEPENDENCY_LABEL_WIDTH,
  dependencyEdges,
  routeDependencies,
  type Dependency,
  type Edge,
} from "./task-plan-edges";

type PlanEntry = TaskPlanSnapshot["plan"]["entries"][string];

function PlanReasons({ entry }: { entry: PlanEntry }) {
  const { t } = useI18n();
  const reasons = new Set([entry.stop_reason, entry.execution_reason]);
  return (
    <>
      {Array.from(reasons, (reason) =>
        reason && reason !== entry.retired ? (
          <p
            key={reason}
            className="mb-2 whitespace-pre-wrap break-words text-sm"
          >
            {reason}
          </p>
        ) : null,
      )}
      {entry.members?.map((member) => {
        const failed =
          member.status === "FAILED" ||
          member.status === "CANCELLED" ||
          member.status === "ABANDONED" ||
          member.outcome === "could_not";
        const reason = failed && member.outcome_reason;
        if (!reason && !member.intervention) return null;
        return (
          <div key={member.task_id} className="mb-2 break-words text-sm">
            <strong>{member.agent}</strong>
            {reason && <p className="whitespace-pre-wrap">{reason}</p>}
            {member.intervention && (
              <p>
                {t("kanbanInterventions")} · {member.intervention.kind}
              </p>
            )}
          </div>
        );
      })}
    </>
  );
}

export function TaskPlanGraph({
  id,
  snapshot,
  canWrite,
  canSave = false,
  unconfirmed = false,
}: {
  id: string;
  snapshot: TaskPlanSnapshot;
  canWrite: boolean;
  canSave?: boolean;
  unconfirmed?: boolean;
}) {
  const { t } = useI18n();
  const [open, setOpen] = useState<ReadonlySet<string>>(new Set());
  const [selected, setSelected] = useState<Edge | null>(null);
  const [linkStart, setLinkStart] = useState<string>();
  const [linkEnd, setLinkEnd] = useState<string>();
  const editor = useRef<HTMLDetailsElement>(null);
  const resultInput = useRef<HTMLInputElement>(null);
  const [{ routes, gutter }, setLayout] = useState<
    ReturnType<typeof routeDependencies>
  >({ routes: [], gutter: 0 });
  const [proposal, setProposal] = useState("");
  const [reason, setReason] = useState("");
  const [response, setResponse] = useState("");
  const [busy, setBusy] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  const headers = useRef(new Map<string, HTMLElement>());
  const marker = useId().replace(/:/g, "");
  const { entries, revision } = snapshot.plan;
  const partial = isPlanUnconfirmed({ unconfirmed }, snapshot);
  const controls = planControlPermissions({
    canWrite,
    canSave,
    unconfirmed: partial,
  });
  const edges = useMemo(() => dependencyEdges(entries, open), [entries, open]);
  const visible = Object.values(entries).filter((entry) => !entry.retired);
  const retired = Object.values(entries).filter((entry) => entry.retired);
  const tainted = new Set(snapshot.tainted_tasks);
  const taints = snapshot.confirmed_taints ?? [];
  const register =
    (task: string): RefCallback<HTMLElement> =>
    (element) => {
      if (element) headers.current.set(task, element);
      else headers.current.delete(task);
    };
  useLayoutEffect(() => {
    const graph = root.current;
    if (!graph) return;
    const reflow = () => {
      const base = graph.getBoundingClientRect();
      const ports = new Map();
      for (const [task, header] of headers.current) {
        const region = header.parentElement;
        if (!region) continue;
        const box = header.getBoundingClientRect();
        ports.set(task, {
          x: region.getBoundingClientRect().left - base.left,
          y: box.top - base.top + box.height / 2,
        });
      }
      setLayout(routeDependencies(edges, ports));
    };
    const observer = new ResizeObserver(reflow);
    observer.observe(graph);
    for (const header of headers.current.values()) {
      if (header.parentElement) observer.observe(header.parentElement);
      observer.observe(header);
    }
    reflow();
    return () => observer.disconnect();
  }, [edges, gutter]);
  const focused =
    selected &&
    edges.find(
      (edge) => edge.from === selected.from && edge.to === selected.to,
    );
  const toggle = (task: string) =>
    setOpen((current) => {
      const next = new Set(current);
      if (next.has(task)) next.delete(task);
      else next.add(task);
      return next;
    });
  const connect = (task: string) => {
    if (!linkStart || task === linkStart || linkEnd) {
      setLinkStart(task);
      setLinkEnd(undefined);
      return;
    }
    setLinkEnd(task);
    if (editor.current) editor.current.open = true;
    resultInput.current?.focus();
  };
  const addDependency = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!controls.canEditDependencies) return;
    const fields = new FormData(event.currentTarget);
    const from = String(fields.get("from"));
    const to = String(fields.get("to"));
    const result = String(fields.get("result")).trim();
    const receiver = entries[to]?.task;
    if (!receiver || from === to || !result) {
      setResponse(t("planChooseDependency"));
      return;
    }
    const confirmed = [...snapshot.results]
      .reverse()
      .find((record) => record.task === from && record.name === result);
    if (
      receiver.dependencies.some(
        (dependency) =>
          dependency.producer === from && dependency.result === result,
      )
    ) {
      setResponse(t("planDuplicateDependency"));
      return;
    }
    const dependency = {
      producer: from,
      result,
      confirmed_by: confirmed?.by ?? "conductor",
      version: confirmed?.version,
    };
    setProposal(
      JSON.stringify(
        [
          {
            operation: "edit",
            task: {
              ...receiver,
              dependencies: [...receiver.dependencies, dependency],
            },
          },
        ],
        null,
        2,
      ),
    );
  };
  const appendTask = (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!controls.canEditStructure) return;
    const fields = new FormData(event.currentTarget);
    const task = {
      id: String(fields.get("task")).trim(),
      parent: String(fields.get("parent") || "") || null,
      deliverable: String(fields.get("deliverable")).trim(),
      completion_criteria: String(fields.get("criteria")).trim(),
      fold_verification: foldVerification(
        false,
        String(fields.get("foldCommand") ?? ""),
        String(fields.get("foldCriteria") ?? ""),
      ),
      dependencies: [],
    };
    if (
      !task.id ||
      !task.deliverable ||
      !task.completion_criteria ||
      entries[task.id]
    ) {
      setResponse(t("planTaskFieldsRequired"));
      return;
    }
    setProposal(JSON.stringify([{ operation: "append", task }], null, 2));
  };
  const removeDependency = (receiver: string, dependency: Dependency) => {
    if (!controls.canEditDependencies) return;
    const task = entries[receiver]?.task;
    if (!task) return;
    const dependencies = task.dependencies.filter(
      (existing) =>
        existing.producer !== dependency.producer ||
        existing.result !== dependency.result,
    );
    setProposal(
      JSON.stringify(
        [{ operation: "edit", task: { ...task, dependencies } }],
        null,
        2,
      ),
    );
    if (editor.current) editor.current.open = true;
  };
  const send = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!controls.canSubmitProposals) return;
    setBusy(true);
    setResponse("");
    try {
      const operations: unknown = JSON.parse(proposal);
      if (!Array.isArray(operations) || !operations.length) {
        setResponse(t("planProvideChanges"));
        return;
      }
      const result = await sendRequest(
        id,
        {
          task_plan: true,
          expected_revision: revision,
          document: { revision, operations },
          changes: [],
          summary: t("planProposeChange"),
          reason,
        },
        crypto.randomUUID(),
      );
      if (result.plan_review?.status === "refused") {
        setResponse(
          result.plan_review.violations
            .map(({ code, path, message }) => `${code} ${path} — ${message}`)
            .join("\n"),
        );
        return;
      }
      setResponse(
        result.plan_review?.status === "draft"
          ? t("planDraftSaved") + " " + (result.plan_review.reviewing ?? "")
          : t("planSent"),
      );
      setProposal("");
      setReason("");
    } catch (error) {
      setResponse(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  };
  const withdraw = async (proposalId: string) => {
    setBusy(true);
    setResponse("");
    try {
      const label = t("planWithdrawProposal");
      await sendRequest(
        id,
        {
          task_plan: true,
          expected_revision: revision,
          document: { withdraw: proposalId },
          changes: [],
          summary: label,
          reason: label,
        },
        crypto.randomUUID(),
      );
      setResponse(t("planProposal_withdrawn"));
    } catch (error) {
      setResponse(error instanceof Error ? error.message : String(error));
    } finally {
      setBusy(false);
    }
  };
  function regions(parent?: string): ReactElement[] {
    return visible
      .filter(({ task }) => (task.parent ?? undefined) === parent)
      .map((entry) => {
        const { task, execution } = entry;
        const children = visible.some((entry) => entry.task.parent === task.id);
        return (
          <article
            key={task.id}
            className="rounded-xl border border-dotted px-3 py-2"
          >
            <header
              ref={register(task.id)}
              className="flex min-w-0 items-start gap-2"
            >
              {children && (
                <button
                  type="button"
                  className="rounded border px-2"
                  aria-expanded={open.has(task.id)}
                  aria-label={
                    task.id +
                    " " +
                    t(open.has(task.id) ? "planCollapse" : "planExpand")
                  }
                  onClick={() => toggle(task.id)}
                >
                  {open.has(task.id) ? "−" : "+"}
                </button>
              )}
              <div className="min-w-0">
                <h4 className="break-words font-medium">{task.deliverable}</h4>
                <p className="text-sm text-muted-foreground">
                  {task.id} · {t("planState_" + execution)}
                </p>
                {tainted.has(task.id) && (
                  <p className="mt-1 w-fit rounded border border-amber-500/40 bg-amber-500/10 px-2 py-0.5 text-xs">
                    {t("planTaintedTask")}
                  </p>
                )}
              </div>
              {canWrite && visible.length > 1 && (
                <button
                  type="button"
                  className="ml-auto rounded border px-2 text-sm"
                  aria-pressed={task.id === linkStart}
                  disabled={!controls.canEditDependencies}
                  onClick={() => connect(task.id)}
                >
                  {t(
                    linkStart && !linkEnd && task.id !== linkStart
                      ? "planConnectTo"
                      : "planConnectFrom",
                  )}
                </button>
              )}
            </header>
            <p className="mb-2 mt-3 whitespace-pre-wrap text-sm">
              {task.completion_criteria}
            </p>
            <FoldPolicy policy={task.fold_verification} />
            {task.duty_observation && (
              <p className="mb-2 text-sm">
                <strong>{t("planDutyCondition")}</strong>{" "}
                {task.duty_observation.condition}
              </p>
            )}
            <PlanReasons entry={entry} />
            {task.topology && <TopologyPicture doc={task.topology} />}
            {open.has(task.id) && (
              <div className="ml-4 mt-3 space-y-3">{regions(task.id)}</div>
            )}
          </article>
        );
      });
  }
  const displayState = planDisplayState(visible.length, partial);
  return (
    <section className="space-y-3" aria-label={t("planTitle")}>
      <h3 className="font-semibold">{t("planTitle")}</h3>
      {partial && (
        <p
          role="status"
          data-testid="task-plan-unconfirmed"
          className="rounded border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-sm"
        >
          {t("planUnconfirmedWarning")}
        </p>
      )}
      {displayState === "empty" && (
        <p
          data-testid="task-plan-empty"
          className="text-sm text-muted-foreground"
        >
          {t("planEmpty")}
        </p>
      )}
      {taints.length > 0 && (
        <details className="rounded border border-amber-500/40 bg-amber-500/10 px-3 py-2 text-sm">
          <summary>
            {t("planTaints")} · {taints.length}
          </summary>
          <ul className="mt-2 space-y-1">
            {taints.map((taint) => (
              <li key={taint.taint_id} className="break-words">
                {taint.reason ?? t("planTaintHidden")}
              </li>
            ))}
          </ul>
        </details>
      )}
      {snapshot.playbooks && <PlaybookPlanPanel plan={snapshot.playbooks} />}
      {controls.canSaveDraft && (
        <SaveDraft id={id} revision={revision} fromPlan />
      )}
      {visible.length > 0 && (
        <div className="overflow-x-auto">
          <div
            ref={root}
            className="relative min-w-fit"
            style={{ paddingLeft: gutter }}
          >
            <svg
              className="pointer-events-none absolute inset-0 h-full w-full"
              aria-hidden="true"
            >
              <defs>
                <marker
                  id={marker}
                  viewBox="0 0 10 10"
                  refX="9"
                  refY="5"
                  markerWidth="7"
                  markerHeight="7"
                  orient="auto"
                >
                  <path d="M0 0 L10 5 L0 10z" fill="currentColor" />
                </marker>
              </defs>
              {routes.map(({ edge, line }) => (
                <path
                  key={JSON.stringify([edge.from, edge.to])}
                  d={line}
                  fill="none"
                  stroke="currentColor"
                  markerEnd={"url(#" + marker + ")"}
                  className={
                    edge === focused ? "text-primary" : "text-muted-foreground"
                  }
                />
              ))}
            </svg>
            {routes.map(({ edge, x, y }) => (
              <button
                className="absolute z-10 -translate-x-1/2 -translate-y-1/2 truncate rounded border bg-background px-1 text-xs"
                style={{ left: x, top: y, maxWidth: DEPENDENCY_LABEL_WIDTH }}
                key={JSON.stringify([edge.from, edge.to])}
                type="button"
                aria-pressed={edge === focused}
                aria-label={
                  edge.from +
                  " → " +
                  edge.to +
                  " " +
                  edge.requirements
                    .map(({ dependency }) => dependency.result)
                    .join(", ")
                }
                onClick={() => setSelected(edge)}
              >
                {edge.requirements
                  .map(({ dependency }) => dependency.result)
                  .join(", ")}
              </button>
            ))}
            <div className="min-w-80 space-y-3">{regions()}</div>
          </div>
        </div>
      )}
      {focused && (
        <section className="rounded border p-3 text-sm">
          {focused.requirements.map(({ receiver, dependency }) => (
            <div
              key={JSON.stringify([
                receiver,
                dependency.producer,
                dependency.result,
              ])}
            >
              <strong>
                {dependency.producer} → {receiver}
              </strong>
              <p>{dependency.result}</p>
              <p>
                {typeof dependency.confirmed_by === "string"
                  ? t("planByConductor")
                  : dependency.confirmed_by.exit_point}
              </p>
              <p className="break-all">
                {dependency.version ?? t("planUnconfirmed")}
              </p>
              {canWrite && (
                <button
                  type="button"
                  className="mt-1 rounded border px-2"
                  disabled={!controls.canEditDependencies}
                  onClick={() => removeDependency(receiver, dependency)}
                >
                  {t("planRemoveDependency")}
                </button>
              )}
            </div>
          ))}
        </section>
      )}
      {retired.length > 0 && (
        <details className="rounded border p-3 text-sm">
          <summary>{t("planRetiredTasks")}</summary>
          <ul className="mt-2 space-y-2">
            {retired.map((entry) => (
              <li key={entry.task.id}>
                <strong>{entry.task.deliverable}</strong>
                <p>
                  {entry.task.id} · {t("planState_" + entry.execution)}
                </p>
                <p>{entry.retired}</p>
                <PlanReasons entry={entry} />
              </li>
            ))}
          </ul>
        </details>
      )}
      {snapshot.observations.map((wait) => (
        <div key={wait.id} className="rounded border p-2 text-sm">
          <strong>
            {t(
              wait.event_id
                ? "planObserved"
                : wait.released
                  ? "planObservationReleased"
                  : "planWaitingForDuty",
            )}
          </strong>{" "}
          {wait.condition}
        </div>
      ))}
      {snapshot.proposals.map((draft) => (
        <details key={draft.id} className="rounded border p-2 text-sm">
          <summary>
            {t("planProposal_" + draft.status)} · {draft.reason}
          </summary>
          <pre className="overflow-auto">
            {JSON.stringify(draft.change.operations, null, 2)}
          </pre>
          {!!draft.waits?.length && (
            <ul className="space-y-1">
              {draft.waits.map(({ consumer, dependency, status }) => (
                <li
                  key={JSON.stringify([
                    consumer,
                    dependency.producer,
                    dependency.result,
                  ])}
                >
                  {dependency.producer} → {consumer} · {dependency.result} ·{" "}
                  {t("planWait_" + status)}
                </li>
              ))}
            </ul>
          )}
          {draft.can_withdraw && (
            <button
              type="button"
              className="rounded border px-2"
              disabled={busy}
              onClick={() => void withdraw(draft.id)}
            >
              {t("planWithdrawProposal")}
            </button>
          )}
        </details>
      ))}
      {canWrite && (
        <details ref={editor} className="rounded border p-3">
          <summary>{t("planProposeChange")}</summary>
          <form
            onSubmit={appendTask}
            className="my-3 grid gap-2 sm:grid-cols-2"
          >
            <label>
              {t("planTaskId")}
              <input
                name="task"
                required
                maxLength={80}
                className="block w-full rounded border bg-background"
              />
            </label>
            <label>
              {t("planParent")}
              <select
                name="parent"
                className="block w-full rounded border bg-background"
              >
                <option value="">{t("planRoot")}</option>
                {visible.map(({ task }) => (
                  <option key={task.id} value={task.id}>
                    {task.id}
                  </option>
                ))}
              </select>
            </label>
            <label>
              {t("planDeliverable")}
              <input
                name="deliverable"
                required
                className="block w-full rounded border bg-background"
              />
            </label>
            <label>
              {t("planCompletionCriteria")}
              <input
                name="criteria"
                required
                className="block w-full rounded border bg-background"
              />
            </label>
            <label>
              {t("foldCommand")}
              <textarea
                name="foldCommand"
                maxLength={2000}
                className="block w-full rounded border bg-background"
              />
            </label>
            <label>
              {t("foldCriteria")}
              <textarea
                name="foldCriteria"
                maxLength={4000}
                className="block w-full rounded border bg-background"
              />
            </label>
            <button
              className="justify-self-start rounded border px-2"
              disabled={!controls.canEditStructure}
            >
              {t("planDraftTask")}
            </button>
          </form>
          {visible.length > 1 && (
            <form
              onSubmit={addDependency}
              className="my-3 flex flex-wrap items-end gap-2"
            >
              <label>
                {t("planProducer")}
                <select
                  name="from"
                  value={linkStart ?? ""}
                  onChange={(event) => setLinkStart(event.target.value)}
                  className="block rounded border bg-background"
                >
                  <option value="" disabled>
                    {t("planProducer")}
                  </option>
                  {visible.map(({ task }) => (
                    <option key={task.id}>{task.id}</option>
                  ))}
                </select>
              </label>
              <label>
                {t("planReceiver")}
                <select
                  name="to"
                  value={linkEnd ?? ""}
                  onChange={(event) => setLinkEnd(event.target.value)}
                  className="block rounded border bg-background"
                >
                  <option value="" disabled>
                    {t("planReceiver")}
                  </option>
                  {visible.map(({ task }) => (
                    <option key={task.id}>{task.id}</option>
                  ))}
                </select>
              </label>
              <label>
                {t("planRequiredResult")}
                <input
                  ref={resultInput}
                  name="result"
                  required
                  className="block rounded border bg-background"
                />
              </label>
              <button
                className="rounded border px-2"
                disabled={!controls.canEditDependencies}
              >
                {t("planDraftDependency")}
              </button>
            </form>
          )}
          <form onSubmit={send} className="grid gap-2">
            <label>
              {t("planOperations")}
              <textarea
                className="block w-full rounded border bg-background font-mono"
                rows={6}
                value={proposal}
                onChange={(event) => setProposal(event.target.value)}
                required
              />
            </label>
            <label>
              {t("planReason")}
              <input
                className="block w-full rounded border bg-background"
                value={reason}
                onChange={(event) => setReason(event.target.value)}
                required
              />
            </label>
            <button
              className="justify-self-start rounded border px-2"
              disabled={busy || !controls.canSubmitProposals}
            >
              {t("planSend")}
            </button>
          </form>
        </details>
      )}
      {response && (
        <p role="status" className="mt-2 text-sm">
          {response}
        </p>
      )}
    </section>
  );
}
