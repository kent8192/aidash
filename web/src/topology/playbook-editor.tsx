// The Playbook editor (#1498): several Tasks in Task Plan form, each with a
// team of seats, plus the texts. It extends the Graph View team editor and
// shows each violation under the Task or seat its path names.
import { useRef, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useI18n } from "../ui";
import { registryCreate } from "../generated/aidash";
import { importPlaybookFile } from "./api";
import { useTenantActions } from "../tenant-administration";
import type { State } from "../types";
import {
  DESCRIPTION_MAX,
  GOAL_EXAMPLE_MAX,
  INPUTS_MAX,
  INPUT_NAME_MAX,
  TASKS_MAX,
  TEXT_MAX,
  chars,
  editablePlaybook,
  emptyPlaybook,
  emptyTask,
  playbookTopology,
  playbookViolations,
  agentMissingRows,
  readPlaybookUpload,
  taskViolations,
  violationsAt,
  violationsFromError,
  violationText,
  type Playbook,
  type MissingAgentRow,
  type PlaybookTask,
  type PlaybookTopology,
  type Seat,
  type Violation,
} from "./playbook";
import { StructureFields, TextField, FieldCount, inputStyle } from "./fields";
import type { Topology } from "./document";

/** A character count against one of the contract's limits. */
function Count({ value, max }: { value: string; max: number }) {
  return (
    <span
      className={
        "ml-2 text-xs tabular " +
        (chars(value) > max ? "text-destructive" : "text-muted-foreground")
      }
    >
      {chars(value)} / {max}
    </span>
  );
}

function ViolationList({
  violations,
  label,
}: {
  violations: Violation[];
  label: string;
}) {
  if (!violations.length) return null;
  return (
    <ul aria-label={label} className="text-xs text-destructive">
      {violations.map((violation, index) => (
        <li key={index}>
          {violation.path || "/"}: {violationText(violation)}
        </li>
      ))}
    </ul>
  );
}

function TeamEditor({
  task,
  taskPath,
  violations,
  change,
}: {
  task: PlaybookTask;
  taskPath: string;
  violations: Violation[];
  change: (task: PlaybookTask) => void;
}) {
  const { t } = useI18n();
  const team = task.topology;
  const update = (next: Partial<PlaybookTopology>) => {
    if (!team) return;
    change({ ...task, topology: { ...team, ...next } });
  };
  if (!team)
    return (
      <button
        type="button"
        className="justify-self-start rounded border px-2"
        onClick={() =>
          change({ ...task, topology: emptyTask(task.id).topology ?? null })
        }
      >
        {t("playbookAddTeam")}
      </button>
    );
  const doc: Topology = playbookTopology(task);
  return (
    <StructureFields
      doc={doc}
      seats={team.participants}
      change={(next) => {
        const kept = new Set(
          next.participants.map((participant) => participant.id),
        );
        update({
          participants: team.participants.filter((seat) => kept.has(seat.id)),
          shape: next.shape,
          threads: next.threads,
          entry_points: next.entry_points,
          exit_points: next.exit_points,
          why_entry_exit: next.why_entry_exit,
          load_balancing: next.load_balancing,
        });
      }}
      changeSeat={(seat) =>
        update({
          participants: team.participants.map((current) =>
            current.id === seat.id ? seat : current,
          ),
        })
      }
      addSeat={(id) =>
        update({
          participants: [
            ...team.participants,
            { id, kind: "any", why: "" } satisfies Seat,
          ],
        })
      }
      seatViolations={(seat) =>
        violationsAt(violations, `${taskPath}/topology/participants/${seat.id}`)
      }
    />
  );
}

function TaskEditor({
  task,
  index,
  value,
  change,
  violations,
}: {
  task: PlaybookTask;
  index: number;
  value: Playbook;
  change: (value: Playbook) => void;
  violations: Violation[];
}) {
  const { t } = useI18n();
  const taskPath = `/tasks/${task.id}`;
  const update = (next: Partial<PlaybookTask>) =>
    change({
      ...value,
      tasks: value.tasks.map((current, at) =>
        at === index ? { ...current, ...next } : current,
      ),
    });
  const others = value.tasks.filter((_, at) => at !== index);
  const rename = (id: string) => {
    if (
      !id.trim() ||
      id === task.id ||
      value.tasks.some((candidate) => candidate.id === id)
    )
      return;
    change({
      ...value,
      tasks: value.tasks.map((current, at) => {
        const renamed = at === index ? { ...current, id } : { ...current };
        return {
          ...renamed,
          ...(renamed.parent === task.id ? { parent: id } : {}),
          dependencies: (renamed.dependencies ?? []).map((dependency) =>
            dependency.producer === task.id
              ? { ...dependency, producer: id }
              : dependency,
          ),
        };
      }),
    });
  };
  const exitPoints = task.topology?.exit_points ?? [];
  return (
    <fieldset className="grid gap-2 rounded border border-border p-2">
      <legend>
        {t("playbookTask")} · {task.id || index + 1}
      </legend>
      <ViolationList
        violations={taskViolations(violations, task, index)}
        label={t("playbookTaskViolations")}
      />
      <TextField
        label={t("playbookTaskId")}
        value={task.id}
        save={(id) => rename(id)}
      />
      <label>
        {t("playbookDeliverable")}
        <textarea
          key={task.deliverable}
          rows={2}
          className={inputStyle}
          defaultValue={task.deliverable}
          onBlur={(e) => {
            if (e.target.value !== task.deliverable)
              update({ deliverable: e.target.value });
          }}
        />
      </label>
      <label>
        {t("playbookCompletionCriteria")}
        <textarea
          key={task.completion_criteria}
          rows={2}
          className={inputStyle}
          defaultValue={task.completion_criteria}
          onBlur={(e) => {
            if (e.target.value !== task.completion_criteria)
              update({ completion_criteria: e.target.value });
          }}
        />
      </label>
      <label>
        {t("playbookParent")}
        <select
          className={inputStyle}
          value={task.parent ?? ""}
          onChange={(e) =>
            update({ parent: e.target.value ? e.target.value : undefined })
          }
        >
          <option value="">{t("playbookParentNone")}</option>
          {others.map((candidate) => (
            <option key={candidate.id} value={candidate.id}>
              {candidate.id}
            </option>
          ))}
        </select>
      </label>
      <fieldset className="grid gap-2">
        <legend>{t("playbookDependencies")}</legend>
        {(task.dependencies ?? []).map((dependency, position) => (
          <div key={position} className="grid gap-1 rounded border p-2">
            <label>
              {t("playbookDependencyProducer")}
              <select
                className={inputStyle}
                value={dependency.producer}
                onChange={(e) =>
                  update({
                    dependencies: (task.dependencies ?? []).map(
                      (candidate, at) =>
                        at === position
                          ? { ...candidate, producer: e.target.value }
                          : candidate,
                    ),
                  })
                }
              >
                {value.tasks.map((candidate) => (
                  <option key={candidate.id} value={candidate.id}>
                    {candidate.id}
                  </option>
                ))}
              </select>
            </label>
            <TextField
              label={t("playbookDependencyResult")}
              value={dependency.result}
              save={(result) =>
                update({
                  dependencies: (task.dependencies ?? []).map(
                    (candidate, at) =>
                      at === position ? { ...candidate, result } : candidate,
                  ),
                })
              }
            />
            <label>
              {t("playbookConfirmedBy")}
              <select
                className={inputStyle}
                value={
                  typeof dependency.confirmed_by === "string"
                    ? "conductor"
                    : "exit:" + dependency.confirmed_by.exit_point
                }
                onChange={(e) => {
                  const confirmed_by =
                    e.target.value === "conductor"
                      ? ("conductor" as const)
                      : { exit_point: e.target.value.slice("exit:".length) };
                  update({
                    dependencies: (task.dependencies ?? []).map(
                      (candidate, at) =>
                        at === position
                          ? { ...candidate, confirmed_by }
                          : candidate,
                    ),
                  });
                }}
              >
                <option value="conductor">
                  {t("playbookConfirmerConductor")}
                </option>
                {exitPoints.map((exit) => (
                  <option key={exit} value={"exit:" + exit}>
                    {t("playbookConfirmerExit")} · {exit}
                  </option>
                ))}
              </select>
            </label>
            <button
              type="button"
              className="justify-self-start underline"
              onClick={() =>
                update({
                  dependencies: (task.dependencies ?? []).filter(
                    (_, at) => at !== position,
                  ),
                })
              }
            >
              {t("remove")}
            </button>
          </div>
        ))}
        <button
          type="button"
          className="justify-self-start rounded border px-2"
          disabled={!value.tasks.length}
          onClick={() =>
            update({
              dependencies: [
                ...(task.dependencies ?? []),
                {
                  producer: value.tasks[0].id,
                  result: "",
                  confirmed_by: "conductor",
                },
              ],
            })
          }
        >
          {t("playbookAddDependency")}
        </button>
      </fieldset>
      <TeamEditor
        task={task}
        taskPath={taskPath}
        violations={violations}
        change={(next) =>
          change({
            ...value,
            tasks: value.tasks.map((current, at) =>
              at === index ? next : current,
            ),
          })
        }
      />
    </fieldset>
  );
}

/** The structured Playbook editor. */
export function PlaybookFields({
  value,
  change,
  violations = [],
}: {
  value: Playbook;
  change: (value: Playbook) => void;
  violations?: Violation[];
}) {
  const { t } = useI18n();
  const [selected, setSelected] = useState(0);
  const [newTask, setNewTask] = useState("");
  const index = Math.min(selected, Math.max(0, value.tasks.length - 1));
  const task = value.tasks[index];
  const inputs = value.inputs ?? [];
  const available =
    !!newTask.trim() &&
    !value.tasks.some((candidate) => candidate.id === newTask.trim());
  return (
    <div className="grid gap-3">
      <label>
        {t("playbookDescription")}
        <Count value={value.description} max={DESCRIPTION_MAX} />
        <textarea
          key={value.description}
          rows={4}
          className={inputStyle}
          defaultValue={value.description}
          onBlur={(e) => {
            if (e.target.value !== value.description)
              change({ ...value, description: e.target.value });
          }}
        />
      </label>
      <fieldset className="grid gap-2">
        <legend>
          {t("playbookInputs")} · {inputs.length} / {INPUTS_MAX}
        </legend>
        {inputs.map((input, position) => (
          <div key={position} className="grid gap-1 rounded border p-2">
            <label>
              {t("playbookInputName")}
              <FieldCount value={input.name} max={INPUT_NAME_MAX} />
              <input
                key={input.name}
                className={inputStyle}
                defaultValue={input.name}
                onBlur={(e) => {
                  if (e.target.value === input.name) return;
                  change({
                    ...value,
                    inputs: inputs.map((candidate, at) =>
                      at === position
                        ? { ...candidate, name: e.target.value }
                        : candidate,
                    ),
                  });
                }}
              />
            </label>
            <label>
              {t("playbookInputDescription")}
              <FieldCount value={input.description} max={TEXT_MAX} />
              <textarea
                key={input.description}
                rows={2}
                className={inputStyle}
                defaultValue={input.description}
                onBlur={(e) => {
                  if (e.target.value === input.description) return;
                  change({
                    ...value,
                    inputs: inputs.map((candidate, at) =>
                      at === position
                        ? { ...candidate, description: e.target.value }
                        : candidate,
                    ),
                  });
                }}
              />
            </label>
            <button
              type="button"
              className="justify-self-start underline"
              onClick={() =>
                change({
                  ...value,
                  inputs: inputs.filter((_, at) => at !== position),
                })
              }
            >
              {t("remove")}
            </button>
          </div>
        ))}
        <button
          type="button"
          className="justify-self-start rounded border px-2"
          disabled={inputs.length >= INPUTS_MAX}
          onClick={() =>
            change({
              ...value,
              inputs: [...inputs, { name: "", description: "" }],
            })
          }
        >
          {t("playbookAddInput")}
        </button>
      </fieldset>
      <label>
        {t("playbookGoalExample")}
        <Count value={value.goal_example ?? ""} max={GOAL_EXAMPLE_MAX} />
        <textarea
          key={value.goal_example ?? ""}
          rows={3}
          className={inputStyle}
          defaultValue={value.goal_example ?? ""}
          onBlur={(e) => {
            if (e.target.value !== (value.goal_example ?? ""))
              change({ ...value, goal_example: e.target.value });
          }}
        />
      </label>
      <fieldset className="grid gap-2">
        <legend>
          {t("playbookTasks")} · {value.tasks.length} / {TASKS_MAX}
        </legend>
        <div className="flex flex-wrap items-end gap-2">
          <label>
            {t("playbookTask")}
            <select
              aria-label={t("playbookTask")}
              className={inputStyle}
              value={index}
              onChange={(e) => setSelected(Number(e.target.value))}
            >
              {value.tasks.map((candidate, at) => (
                <option key={at} value={at}>
                  {candidate.id || at + 1}
                </option>
              ))}
            </select>
          </label>
          <button
            type="button"
            className="rounded border px-2"
            disabled={value.tasks.length <= 1}
            onClick={() => {
              if (value.tasks.length <= 1) return;
              change({
                ...value,
                tasks: value.tasks.filter((_, at) => at !== index),
              });
              setSelected(Math.max(0, index - 1));
            }}
          >
            {t("playbookRemoveTask")}
          </button>
          <label>
            {t("playbookNewTaskId")}
            <input
              className={inputStyle}
              value={newTask}
              onChange={(e) => setNewTask(e.target.value)}
            />
          </label>
          <button
            type="button"
            className="rounded border px-2"
            disabled={!available || value.tasks.length >= TASKS_MAX}
            onClick={() => {
              if (!available || value.tasks.length >= TASKS_MAX) return;
              const id = newTask.trim();
              change({ ...value, tasks: [...value.tasks, emptyTask(id)] });
              setSelected(value.tasks.length);
              setNewTask("");
            }}
          >
            {t("playbookAddTask")}
          </button>
        </div>
        {task && (
          <TaskEditor
            key={index}
            task={task}
            index={index}
            value={value}
            change={change}
            violations={violations}
          />
        )}
      </fieldset>
    </div>
  );
}

/** The structured editor plus the raw document the form submits. */
export function PlaybookDocumentField({
  text,
  change,
  violations = [],
}: {
  text: string;
  change: (text: string) => void;
  violations?: Violation[];
}) {
  const { t } = useI18n();
  let doc: Playbook | null = null;
  try {
    doc = editablePlaybook(JSON.parse(text));
  } catch {
    doc = null;
  }
  const local = doc ? playbookViolations(doc) : [];
  const all = [...local, ...violations];
  return (
    <>
      {doc ? (
        <PlaybookFields
          value={doc}
          change={(next) => change(JSON.stringify(next, null, 2))}
          violations={all}
        />
      ) : (
        <p role="alert">{t("playbookInvalidDocument")}</p>
      )}
      <label className="block">
        {t("playbookDocument")}
        <textarea
          name="config"
          rows={14}
          className="w-full rounded border p-2 font-mono text-xs"
          value={text}
          onChange={(e) => change(e.target.value)}
        />
      </label>
      <ViolationList violations={all} label={t("playbookViolations")} />
    </>
  );
}

/** Import one Playbook file, as authoring accepts it. */
export function PlaybookImport() {
  const { t } = useI18n();
  const client = useQueryClient();
  const [notice, setNotice] = useState("");
  const [missing, setMissing] = useState<MissingAgentRow[]>([]);
  const [problems, setProblems] = useState<Violation[]>([]);
  const [busy, setBusy] = useState(false);
  return (
    <details
      className="rounded border p-2"
      open={Boolean(notice || missing.length || problems.length) || undefined}
    >
      <summary>{t("playbookImport")}</summary>
      <p className="text-xs text-muted-foreground">{t("playbookImportHelp")}</p>
      <input
        type="file"
        accept=".json,application/json"
        aria-label={t("playbookImport")}
        className="block"
        disabled={busy}
        onChange={async (event) => {
          const file = event.target.files?.[0];
          if (!file) return;
          setMissing([]);
          setProblems([]);
          setNotice("");
          const upload = readPlaybookUpload(await file.text());
          if (!upload.ok) {
            setNotice(upload.message);
            return;
          }
          if (upload.violations.length) {
            setProblems(upload.violations);
            setNotice(t("playbookImportInvalid"));
            return;
          }
          setBusy(true);
          try {
            const entry = await importPlaybookFile(upload.file);
            setNotice(
              t("playbookImportedRegistered") +
                " · " +
                entry.id +
                "@" +
                entry.version +
                " · " +
                t("playbookNotApproved"),
            );
            void client.invalidateQueries({
              queryKey: ["registry-versions"],
            });
          } catch (error) {
            const server = violationsFromError(error);
            const rows = agentMissingRows(upload.file.config, server);
            setMissing(rows);
            setProblems(
              server.filter((violation) => violation.code !== "agent_missing"),
            );
            setNotice(
              server.length
                ? t("playbookImportRefused")
                : error instanceof Error
                  ? error.message
                  : String(error),
            );
          } finally {
            setBusy(false);
          }
        }}
      />
      {notice && <p role="status">{notice}</p>}
      {missing.length > 0 && (
        <ul aria-label={t("playbookMissingAgents")} className="text-xs">
          {missing.map((row) => (
            <li key={row.path}>
              <span className="font-mono">{row.agent || row.seat}</span>{" "}
              <span className="text-muted-foreground">· {row.seat}</span>
            </li>
          ))}
        </ul>
      )}
      {problems.length > 0 && (
        <ViolationList violations={problems} label={t("playbookViolations")} />
      )}
    </details>
  );
}

/** The Registry form's Playbook authoring field. */
export function PlaybookAuthoringField({
  violations = [],
}: {
  violations?: Violation[];
}) {
  const [text, change] = useState(() =>
    JSON.stringify(emptyPlaybook(), null, 2),
  );
  return (
    <div className="grid gap-3">
      <PlaybookDocumentField
        text={text}
        change={change}
        violations={violations}
      />
      <PlaybookImport />
    </div>
  );
}

/** Edit one Playbook into a new Registry version. */
export function PlaybookVersionEditor({
  entry,
  access,
}: {
  entry: {
    id: string;
    version: string;
    kind: string;
    name: Record<string, string>;
    description: Record<string, string>;
    capabilities: string[];
    tags: string[];
    languages: string[];
    schema: unknown;
    config: unknown;
  };
  access: State["access"];
}) {
  const { t } = useI18n();
  const { can } = useTenantActions(access);
  const client = useQueryClient();
  const [text, change] = useState(() => JSON.stringify(entry.config, null, 2));
  const [version, setVersion] = useState("");
  const [notice, setNotice] = useState("");
  const [violations, setViolations] = useState<Violation[]>([]);
  const [busy, setBusy] = useState(false);
  const attempt = useRef<{ signature: string; key: string }>(undefined);
  if (!can("registry.create")) return null;
  return (
    <details>
      <summary>{t("playbookEdit")}</summary>
      <form
        className="grid gap-2"
        onSubmit={async (e) => {
          e.preventDefault();
          if (busy || !version.trim() || version === entry.version) return;
          setBusy(true);
          setViolations([]);
          try {
            const config = JSON.parse(text);
            const doc = editablePlaybook(config);
            const found = doc ? playbookViolations(doc) : [];
            if (!doc || found.length) {
              setViolations(
                doc
                  ? found
                  : [{ path: "", message: t("playbookInvalidDocument") }],
              );
              return;
            }
            const body = {
              ...entry,
              version: version.trim(),
              config,
            };
            const signature = JSON.stringify(body);
            if (attempt.current?.signature !== signature)
              attempt.current = { signature, key: crypto.randomUUID() };
            await registryCreate(
              body as unknown as Parameters<typeof registryCreate>[0],
              { headers: { "Idempotency-Key": attempt.current.key } },
            );
            await client.invalidateQueries({ queryKey: ["registry-versions"] });
            setNotice(t("saved") + " · " + entry.id + "@" + version);
          } catch (err) {
            setViolations(violationsFromError(err));
            setNotice(String(err));
          } finally {
            setBusy(false);
          }
        }}
      >
        <PlaybookDocumentField
          text={text}
          change={change}
          violations={violations}
        />
        <label>
          {t("version")}
          <input
            className="ml-2 border"
            required
            value={version}
            onChange={(e) => setVersion(e.target.value)}
          />
        </label>
        <button
          className="justify-self-start rounded border px-2"
          disabled={busy || !version || version === entry.version}
        >
          {t("topSaveVersion")}
        </button>
        {notice && <p role="status">{notice}</p>}
      </form>
    </details>
  );
}
