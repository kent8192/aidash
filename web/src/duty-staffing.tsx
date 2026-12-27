/** Who carries out a Duty made from a template: the Agent the person picks,
 *  and the Task Model when that Agent has none of its own (#1154). Shared by
 *  the Marketplace's templates and the ones an app opens. */
import { useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { useQuery } from "@tanstack/react-query";
import { authorizationCatalog, registryList } from "./generated/aidash";
import { Field, useI18n } from "./ui";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import { DisplayState } from "./record-view";
import { useTaskModel } from "./task-model-fields";
import type { TaskModelFields } from "./task-model";
import type { State } from "./types";
import { agentChoices, agentKey, type AgentRef } from "./duty-templates-model";

const copy = {
  "en-US": {
    agent: "Agent",
    chooseAgent: "Choose an Agent",
    conductor: "Conductor (chooses the team for the Goal)",
    agentId: "Agent ID",
    agentVersion: "Agent version",
  },
  "ja-JP": {
    agent: "Agent",
    chooseAgent: "Agent を選択",
    conductor: "Conductor（ゴールに合わせて担当を選ぶ）",
    agentId: "Agent ID",
    agentVersion: "Agent のバージョン",
  },
};

type ModelRun = <T>(
  action: (fields: TaskModelFields) => Promise<T>,
) => Promise<T>;

/** The Task Model pick for an installed Duty whose Agent has no model of its
 *  own (#1154); it reports readiness and the submit wrapper to the dialog. */
function TemplateTaskModel({
  data,
  agent,
  conductor,
  node,
  onChange,
}: {
  data: State;
  agent: AgentRef | undefined;
  /** The Conductor carries the Duty out; its model is optional. */
  conductor: boolean;
  node?: string;
  onChange: (ready: boolean, run: ModelRun) => void;
}) {
  const entry = agent
    ? data.registry.find(
        (e) =>
          e.kind === "agent" &&
          e.id === agent.id &&
          e.version === agent.version,
      )
    : undefined;
  const taskModel = useTaskModel(
    data,
    entry,
    node,
    undefined,
    conductor,
    conductor,
  );
  useEffect(() => onChange(taskModel.ready, taskModel.run));
  return (
    <>
      {taskModel.fields}
      {taskModel.dialog}
    </>
  );
}

export type DutyStaffing = {
  agent: AgentRef | undefined;
  /** An Agent or the Conductor is chosen, with a model when it needs one. */
  ready: boolean;
  loading: boolean;
  run: ModelRun;
  fields: ReactNode;
};

export function useDutyStaffing({
  tenant,
  node,
  open,
  suggested,
  conductor = false,
}: {
  tenant: string;
  /** The Node whose Catalog Approvals decide which Agents may be chosen. */
  node?: string;
  open: boolean;
  /** Chosen at first, when the person may choose it. */
  suggested?: AgentRef | null;
  /** The template hands its work to the Conductor unless an Agent is picked
   *  (#1659). */
  conductor?: boolean;
}): DutyStaffing {
  const { locale } = useI18n();
  const words = copy[locale];
  const agents = useQuery({
    queryKey: ["duty-template", "agents", tenant, node],
    queryFn: async () => {
      const readable = (await registryList({ kind: "agent" })).map(
        (entry): AgentRef => ({ id: entry.id, version: entry.version }),
      );
      // The approvals narrow the choice when the person may read them.
      const approvals = node
        ? await authorizationCatalog(tenant, { node }).catch(() => undefined)
        : undefined;
      return agentChoices(readable, approvals);
    },
    enabled: open,
    retry: false,
  });
  const [chosen, setChosen] = useState<string>();
  const [manual, setManual] = useState<AgentRef>({ id: "", version: "" });
  // The Task Model picker lives in the dashboard State, which only a signed-in
  // dashboard provides; an Agent with its own model needs no pick.
  const display = useContext(DisplayState);
  const modelRun = useRef<ModelRun | undefined>(undefined);
  const [modelReady, setModelReady] = useState(true);
  const choices = agents.data ?? [];
  const wanted = suggested ? agentKey(suggested) : undefined;
  const initial =
    choices.find((value) => agentKey(value) === wanted) ??
    (choices.length === 1 && !conductor ? choices[0] : undefined);
  const choice = chosen ?? (initial ? agentKey(initial) : "");
  const agent: AgentRef | undefined = choices.length
    ? choices.find((value) => agentKey(value) === choice)
    : manual.id.trim() && manual.version.trim()
      ? { id: manual.id.trim(), version: manual.version.trim() }
      : undefined;
  const conducted = conductor && !agent;
  return {
    agent,
    ready: (Boolean(agent) || conducted) && modelReady,
    loading: agents.isLoading,
    run: (action) => (modelRun.current ? modelRun.current(action) : action({})),
    fields: (
      <>
        {choices.length ? (
          <Field label={words.agent}>
            <NativeSelect
              value={choice}
              onChange={(event) => setChosen(event.target.value)}
            >
              <option value="">
                {conductor ? words.conductor : words.chooseAgent}
              </option>
              {choices.map((value) => (
                <option key={agentKey(value)} value={agentKey(value)}>
                  {agentKey(value)}
                </option>
              ))}
            </NativeSelect>
          </Field>
        ) : (
          !agents.isLoading && (
            <div className="grid gap-3 sm:grid-cols-2">
              <Field label={words.agentId}>
                <Input
                  value={manual.id}
                  onChange={(event) =>
                    setManual({ ...manual, id: event.target.value })
                  }
                />
              </Field>
              <Field label={words.agentVersion}>
                <Input
                  value={manual.version}
                  onChange={(event) =>
                    setManual({ ...manual, version: event.target.value })
                  }
                />
              </Field>
            </div>
          )
        )}
        {display && (
          <TemplateTaskModel
            data={display}
            agent={agent}
            conductor={conducted}
            node={node}
            onChange={(ready, run) => {
              modelRun.current = run;
              setModelReady(ready);
            }}
          />
        )}
      </>
    ),
  };
}
