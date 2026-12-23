// Reading a Playbook (#1497 contract §5): the full text of every field, used
// where a person judges a version, approves it, or pins it to a Duty. Export
// writes that same Registry entry as one JSON file.
import { useQuery } from "@tanstack/react-query";
import { registryGet } from "../generated/aidash";
import { transportGeneration } from "../transport";
import { useI18n } from "../ui";
import { editableDocument } from "./edit-model";
import {
  playbookExport,
  playbookTopology,
  taskViolations,
  violationsAt,
  violationText,
  type Playbook,
  type Seat,
  type Violation,
} from "./playbook";
import { TopologyPicture } from "./picture";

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

function Field({ label, value }: { label: string; value?: string }) {
  return (
    <div className="grid gap-0.5">
      <dt className="text-xs text-muted-foreground">{label}</dt>
      <dd className="whitespace-pre-wrap text-sm">
        {value?.trim() ? value : "—"}
      </dd>
    </div>
  );
}

function SeatReading({
  seat,
  violations = [],
}: {
  seat: Seat;
  violations?: Violation[];
}) {
  const { t } = useI18n();
  return (
    <li className="grid gap-1 rounded border border-border p-2">
      <ViolationList
        violations={violations}
        label={t("playbookSeatViolations")}
      />
      <div className="flex flex-wrap items-center gap-2">
        <span className="font-mono text-xs">{seat.id}</span>
        <span className="text-xs">{t(seat.kind)}</span>
        {!seat.ref?.trim() && (
          <span className="text-xs">{t("playbookOpenSeat")}</span>
        )}
        {seat.harness && <span className="text-xs">{seat.harness}</span>}
      </div>
      <dl className="grid gap-1 sm:grid-cols-2">
        <Field
          label={
            seat.kind === "person"
              ? t("playbookPersonRef")
              : seat.kind === "node"
                ? t("playbookNodeRef")
                : t("playbookSeatRef")
          }
          value={seat.ref}
        />
        {seat.kind === "node" && seat.agent && (
          <Field label={t("topNodeAgent")} value={seat.agent} />
        )}
        <Field label={t("playbookSeatDescription")} value={seat.description} />
        <Field label={t("topWhy")} value={seat.why} />
        <Field label={t("playbookInstruction")} value={seat.instruction} />
        {seat.kind === "agent" && (
          <Field label={t("topFallbackModel")} value={seat.model} />
        )}
      </dl>
    </li>
  );
}

/** The full text of every field of a Playbook. */
export function PlaybookReading({
  playbook,
  name,
  violations = [],
}: {
  playbook: Playbook;
  name?: string;
  violations?: Violation[];
}) {
  const { t } = useI18n();
  return (
    <section
      aria-label={t("playbookReading")}
      className="grid gap-3 rounded border border-border p-3"
    >
      {name && <h3 className="text-sm font-semibold">{name}</h3>}
      <p className="whitespace-pre-wrap text-sm">{playbook.description}</p>
      <section className="grid gap-1">
        <h4 className="text-sm font-medium">{t("playbookInputs")}</h4>
        {playbook.inputs?.length ? (
          <ul className="grid gap-1">
            {playbook.inputs.map((input, index) => (
              <li key={index} className="text-sm">
                <span className="font-mono text-xs">{input.name}</span> ·{" "}
                {input.description}
              </li>
            ))}
          </ul>
        ) : (
          <p className="text-sm text-muted-foreground">—</p>
        )}
      </section>
      <section className="grid gap-1">
        <h4 className="text-sm font-medium">{t("playbookGoalExample")}</h4>
        <p className="whitespace-pre-wrap text-sm">
          {playbook.goal_example?.trim() ? playbook.goal_example : "—"}
        </p>
      </section>
      <section className="grid gap-2">
        <h4 className="text-sm font-medium">{t("playbookTasks")}</h4>
        {playbook.tasks.map((task, taskIndex) => {
          const topology = task.topology;
          const drawable = topology
            ? editableDocument(JSON.stringify(playbookTopology(task)))
            : null;
          const taskPath = `/tasks/${task.id}`;
          return (
            <article
              key={task.id}
              className="grid gap-2 rounded border border-border p-2"
            >
              <h5 className="text-sm font-semibold">
                {t("playbookTask")} · {task.id}
              </h5>
              <ViolationList
                violations={taskViolations(violations, task, taskIndex).filter(
                  (violation) => !violation.path.includes("/participants/"),
                )}
                label={t("playbookTaskViolations")}
              />
              <dl className="grid gap-2 sm:grid-cols-2">
                <Field
                  label={t("playbookDeliverable")}
                  value={task.deliverable}
                />
                <Field
                  label={t("playbookCompletionCriteria")}
                  value={task.completion_criteria}
                />
                {task.required_byproducts?.length ? (
                  <Field
                    label={t("playbookByproducts")}
                    value={task.required_byproducts.join("\n")}
                  />
                ) : null}
                <Field label={t("playbookParent")} value={task.parent ?? ""} />
              </dl>
              <section className="grid gap-1">
                <h6 className="text-xs font-medium">
                  {t("playbookDependencies")}
                </h6>
                {task.dependencies?.length ? (
                  <ul className="grid gap-1">
                    {task.dependencies.map((dependency, index) => (
                      <li key={index} className="text-sm">
                        {dependency.producer} → {dependency.result} ·{" "}
                        {typeof dependency.confirmed_by === "string"
                          ? t("playbookConfirmerConductor")
                          : `${t("playbookConfirmerExit")} · ${dependency.confirmed_by.exit_point}`}
                      </li>
                    ))}
                  </ul>
                ) : (
                  <p className="text-sm text-muted-foreground">—</p>
                )}
              </section>
              <section className="grid gap-1">
                <h6 className="text-xs font-medium">{t("playbookSeats")}</h6>
                {topology?.participants.length ? (
                  <ul className="grid gap-1">
                    {topology.participants.map((seat) => (
                      <SeatReading
                        key={seat.id}
                        seat={seat}
                        violations={violationsAt(
                          violations,
                          `${taskPath}/topology/participants/${seat.id}`,
                        )}
                      />
                    ))}
                  </ul>
                ) : (
                  <p className="text-sm text-muted-foreground">—</p>
                )}
              </section>
              {topology && (
                <dl className="grid gap-2 sm:grid-cols-2">
                  <Field
                    label={t("topEntry")}
                    value={topology.entry_points.join(", ")}
                  />
                  <Field
                    label={t("topExit")}
                    value={topology.exit_points.join(", ")}
                  />
                  <Field label={t("topWhy")} value={topology.why_entry_exit} />
                  <Field
                    label={t("topStructure")}
                    value={topology.threads
                      .map((thread) => thread.id)
                      .join(", ")}
                  />
                </dl>
              )}
              {topology && (
                <details>
                  <summary>{t("topStructure")} · JSON</summary>
                  <pre className="whitespace-pre-wrap break-all text-xs">
                    {JSON.stringify(topology, null, 2)}
                  </pre>
                </details>
              )}
              {drawable && <TopologyPicture doc={drawable} />}
            </article>
          );
        })}
      </section>
    </section>
  );
}

/** A Registry Playbook version, read from the Registry for a person. */
export function PlaybookPreview({
  reference,
}: {
  reference: { id: string; version: string };
}) {
  const { t, local } = useI18n();
  const q = useQuery({
    queryKey: [
      "playbook-definition",
      transportGeneration(),
      reference.id,
      reference.version,
    ],
    queryFn: ({ signal }) =>
      registryGet(
        encodeURIComponent(reference.id),
        encodeURIComponent(reference.version),
        { signal },
      ),
    retry: false,
    gcTime: 0,
  });
  if (q.isError) return <p role="alert">{q.error.message}</p>;
  if (!q.data) return <p role="status">{t("loading")}</p>;
  if (String(q.data.kind) !== "playbook") return null;
  return (
    <PlaybookReading
      playbook={q.data.config as unknown as Playbook}
      name={local(q.data.name)}
    />
  );
}

/** Write one Registry entry as the Playbook file import reads. */
export function exportPlaybookFile(entry: {
  id: string;
  version: string;
  name: Record<string, string>;
  description: Record<string, string>;
  config: unknown;
}) {
  const file = playbookExport(entry);
  const blob = new Blob([JSON.stringify(file, null, 2)], {
    type: "application/json",
  });
  const url = URL.createObjectURL(blob);
  const anchor = document.createElement("a");
  anchor.href = url;
  anchor.download = `${entry.id}-${entry.version}.json`;
  anchor.click();
  URL.revokeObjectURL(url);
}

/** Export a Playbook version as one JSON file. */
export function PlaybookExport({
  entry,
}: {
  entry: {
    id: string;
    version: string;
    name: Record<string, string>;
    description: Record<string, string>;
    config: unknown;
  };
}) {
  const { t } = useI18n();
  return (
    <button
      type="button"
      className="justify-self-start rounded border px-2"
      onClick={() => exportPlaybookFile(entry)}
    >
      {t("playbookExport")}
    </button>
  );
}
