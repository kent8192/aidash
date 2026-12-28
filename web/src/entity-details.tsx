import { PlaybookVersionEditor } from "./topology/playbook-editor";
import { PlaybookExport, PlaybookReading } from "./topology/playbook-view";
import type { Playbook } from "./topology/playbook";
import { DocumentExtraction } from "./agent-documents";
import { Badge as Tag } from "./components/ui/badge";
import { Facts, Hint } from "./components/patterns";
import { ArrowUpRight } from "lucide-react";
import { useQuery } from "@tanstack/react-query";
import type { Entry, Run, State, Task } from "./types";
import { Badge, useI18n } from "./ui";
import { RecordView } from "./record-view";
import { AgentRelationshipGraph } from "./agent-graph";
import { graphCopy } from "./agent-graph/copy";
import type { GraphNode } from "./agent-graph/model";
import {
  CatalogApprovalSection,
  useRegistryVersions,
} from "./catalog-approval";
import { approvalState } from "./catalog-approval-model";
import { ModelSource } from "./model-source";
import { ScriptToolPanel } from "./script-tool-panel";
import { toolReplay } from "./tool-declaration";
import { ReferenceRevocations } from "./capabilities/reference-revoke";
import { registrySourceRevocations } from "./generated/aidash";
import { useNodes } from "./nodes";

type Selection =
  | { kind: "entityDetail"; entity: Entry }
  | { kind: "run"; run: Run; node: string }
  | { kind: "taskDetail"; task: Task };
export function EntityDetails({
  entity,
  data,
  open,
}: {
  entity: Entry;
  data: State;
  open: (selection: Selection) => void;
}) {
  const { local, t, locale, entityName } = useI18n();
  const versions = useRegistryVersions(data.access);
  const same = (value: Entry) =>
    value.id === entity.id &&
    value.version === entity.version &&
    value.kind === entity.kind;
  const version = versions.isError
    ? undefined
    : versions.data?.find((value) => same(value.entry));
  const visible = data.registry.find(same);
  const subject = data.access.kind === "subject" ? data.access : null;
  const node = useNodes().nodes.find((node) => node.address === data.node.id);
  const revocations = useQuery({
    queryKey: [
      "source-reference-revocations",
      subject?.tenant,
      subject?.subject,
      node?.name,
      entity.id,
      entity.version,
    ],
    queryFn: ({ signal }) =>
      registrySourceRevocations(
        encodeURIComponent(entity.id),
        encodeURIComponent(entity.version),
        { node: node!.name },
        { signal },
      ),
    enabled:
      subject !== null && node !== undefined && visible?.kind === "source",
  });
  // Re-resolve on every authorized snapshot instead of retaining the modal's
  // old metadata.
  const current =
    visible ??
    (version && ["unapproved", "withdrawn"].includes(approvalState(version))
      ? version.entry
      : undefined);
  if (!current) return <p role="status">{graphCopy[locale].unavailable}</p>;
  const openNode = (node: GraphNode) => {
    if (!node.available) return;
    if (node.entity) {
      const entry = data.registry.find(
        (value) =>
          value.kind === node.kind &&
          value.id === node.entity?.id &&
          value.version === node.entity?.version,
      );
      if (entry) open({ kind: "entityDetail", entity: entry });
    } else if (node.kind === "run") {
      const run = data.runs.find((value) => value.id === node.resourceId);
      if (run) open({ kind: "run", run, node: data.node.id });
    } else if (node.kind === "task") {
      const task = data.tasks.find((value) => value.id === node.resourceId);
      if (task) open({ kind: "taskDetail", task });
    }
  };
  const replay = toolReplay(current);
  const runs =
    current.kind === "agent"
      ? data.runs.filter(
          (run) =>
            run.agent_id === current.id &&
            run.agent_version === current.version,
        )
      : [];
  return (
    <div className="grid min-w-0 gap-5">
      <header className="grid min-w-0 gap-2">
        <div className="flex min-w-0 flex-wrap items-center gap-2">
          <h3 className="min-w-0 text-[15px] font-semibold text-foreground [overflow-wrap:anywhere]">
            {entityName(current)}
          </h3>
          <Badge value={current.kind} />
          <span className="font-mono text-xs text-muted-foreground tabular">
            v{current.version}
          </span>
        </div>
        <ModelSource entry={current} />
        {current.kind === "playbook" && (
          <PlaybookVersionEditor
            key={current.id + "@" + current.version}
            entry={current}
            access={data.access}
          />
        )}
        {String(current.kind) === "playbook" && (
          <>
            <PlaybookReading
              playbook={current.config as unknown as Playbook}
              name={entityName(current)}
            />
            <PlaybookExport entry={current} />
          </>
        )}
        {current.kind === "agent" && current.config?.model === null && (
          <Hint>
            {t("model")}: {t("taskStartModel")}
          </Hint>
        )}
        {local(current.description) && (
          <Hint>{local(current.description)}</Hint>
        )}
        {current.capabilities.length > 0 && (
          <div className="flex min-w-0 flex-wrap gap-1">
            {current.capabilities.map((capability) => (
              <Tag key={capability} tone="neutral" className="font-mono">
                {capability}
              </Tag>
            ))}
          </div>
        )}
        {replay && (
          <Facts items={[[t("toolReplay"), t(`toolReplay_${replay}`)]]} />
        )}
      </header>
      {current.kind === "agent" && subject && (
        <DocumentExtraction
          key={`${current.id}@${current.version}`}
          id={current.id}
          version={current.version}
          quiet
        />
      )}
      {version && versions.data && (
        <CatalogApprovalSection
          key={`${version.entry.id}@${version.entry.version}`}
          version={version}
          versions={versions.data}
          access={data.access}
        />
      )}
      {current.kind === "tool" &&
        typeof current.config === "object" &&
        current.config !== null &&
        (current.config as { transport?: { transport?: unknown } }).transport
          ?.transport === "script" && (
          <ScriptToolPanel
            key={`script-tool-${current.id}@${current.version}`}
            toolId={current.id}
            version={current.version}
            defaultNode={node?.name ?? ""}
          />
        )}
      {current.kind === "agent" && (
        <AgentRelationshipGraph
          key={JSON.stringify([data.node.id, current.id, current.version])}
          entry={current}
          data={data}
          open={openNode}
        />
      )}
      {current.kind === "source" && (
        <ReferenceRevocations
          key={JSON.stringify([data.node.id, current.id, current.version])}
          references={
            visible
              ? revocations.isError
                ? undefined
                : revocations.data
              : version?.reference_revocations
          }
        />
      )}
      <section className="grid min-w-0 gap-2 border-t border-border pt-4">
        <h4 className="text-[13px] font-semibold text-foreground">
          {t("execution")}
        </h4>
        {runs.length === 0 ? (
          <Hint>{t("empty")}</Hint>
        ) : (
          <ul className="divide-y divide-border rounded-md border border-border">
            {runs.map((run) => (
              <li key={run.id}>
                <button
                  type="button"
                  className="run-choice flex h-9 w-full min-w-0 cursor-pointer items-center gap-2 px-3 text-left text-[13px] transition-colors duration-150 hover:bg-accent"
                  onClick={() => open({ kind: "run", run, node: data.node.id })}
                >
                  <Badge value={run.phase} />
                  <span className="min-w-0 flex-1 truncate">
                    {data.tasks.find((task) => task.id === run.task_id)
                      ?.title || t("task")}
                  </span>
                  <ArrowUpRight aria-hidden className="size-3.5 text-faint" />
                </button>
              </li>
            ))}
          </ul>
        )}
      </section>
      <section className="grid min-w-0 gap-2 border-t border-border pt-4">
        <h4 className="text-[13px] font-semibold text-foreground">
          {t("metadata")}
        </h4>
        <RecordView value={current} />
      </section>
    </div>
  );
}
