import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import type { DutyDefinition } from "../api/types";
import { Loaded } from "../components/form";
import { Facts, Section, type Fact } from "../components/patterns";
import { workingConnections } from "../connections/model";
import { formatGap, nameIn } from "../format";
import { scriptLabel } from "../scripts/model";
import { JsonView, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { dutyWords } from "./copy";

/** Looks up the names a Duty refers to by id. */
const useNames = () => {
  const words = useCopy(dutyWords);
  const { workspace } = useWorkspace();
  const scripts = useQuery(queries.scripts(workspace.id)).data;
  const connections = useQuery(queries.connections(workspace.id)).data;
  return {
    script: (id: string | null) =>
      nameIn(scripts, id, scriptLabel, words.unknown),
    connection: (id: string) =>
      nameIn(connections, id, ({ name }) => name, words.unknown),
  };
};

/** What makes a Duty act, in one phrase. */
export const useTriggerText = (): ((duty: DutyDefinition) => string) => {
  const words = useCopy(dutyWords);
  const { locale } = useI18n();
  const names = useNames();
  return ({ trigger, poll_script_tool_id }) => {
    switch (trigger.trigger_kind) {
      case "schedule": {
        const times = trigger.trigger_config;
        return times.kind === "cron"
          ? words.cron(times.expression, times.time_zone)
          : words.every(formatGap(times.every_seconds, locale));
      }
      case "webhook":
        return words.trigger.webhook;
      case "workspace_event":
        return words.event(trigger.trigger_config.topic);
      case "poll": {
        const { every_seconds, cron } = trigger.trigger_config;
        const script = names.script(poll_script_tool_id);
        const gap = formatGap(every_seconds, locale);
        return cron
          ? words.pollAt(script, gap, cron.expression, cron.time_zone)
          : words.poll(script, gap);
      }
    }
  };
};

/** What a Duty may do on its own, for the person who answers for it. */
export const DutyFacts = ({ definition }: { definition: DutyDefinition }) => {
  const words = useCopy(dutyWords);
  const names = useNames();
  const { workspace } = useWorkspace();
  const connections = useQuery(queries.connections(workspace.id));
  const triggerText = useTriggerText();
  const {
    input,
    trigger,
    connection_id,
    filter_script_tool_id: filter,
    coalesce_by_key,
    initial_participants,
    max_concurrency,
  } = definition;
  const bringsEvents = trigger.trigger_kind !== "schedule";
  const facts: Fact[] = [[words.when, triggerText(definition)]];
  if (connection_id) facts.push([words.reads, names.connection(connection_id)]);
  // A schedule needs neither of these, yet one that has them follows them.
  if (bringsEvents || filter)
    facts.push([words.filter, filter ? names.script(filter) : words.noFilter]);
  if (bringsEvents || coalesce_by_key)
    facts.push([
      words.coalesce,
      coalesce_by_key ? words.latestPerKey : words.everyEvent,
    ]);
  facts.push(
    [
      words.connections,
      <Loaded key="connections" query={connections}>
        {(all) =>
          workingConnections(all)
            .map(({ name }) => name)
            .join(", ") || words.noConnections
        }
      </Loaded>,
    ],
    [words.participants, initial_participants, true],
    ...definition.roster.map(
      ({ agent, count, auto_update }): Fact => [
        agent.agent_id,
        "v" + agent.agent_version + (auto_update ? " ↻" : "") + " × " + count,
      ],
    ),
    [words.concurrency, max_concurrency, true],
  );
  return (
    <>
      <Facts items={facts} />
      {Object.keys(input).length > 0 && (
        <Section title={words.input} level={3}>
          <JsonView value={input} />
        </Section>
      )}
    </>
  );
};
