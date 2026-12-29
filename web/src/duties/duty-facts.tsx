import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import type { Duty, DutyTrigger } from "../api/types";
import { Loaded } from "../components/form";
import { Facts, Section, type Fact } from "../components/patterns";
import { workingConnections } from "../connections/model";
import { formatCredits, formatGap, nameIn } from "../format";
import { JsonView, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { dutyWords } from "./copy";
import { bringsEvents } from "./model";

/** Looks up the names a Duty refers to by id. */
function useNames() {
  const words = useCopy(dutyWords);
  const { workspace } = useWorkspace();
  const scripts = useQuery(queries.scripts(workspace.id)).data;
  const connections = useQuery(queries.connections(workspace.id)).data;
  return {
    script: (id: string) =>
      nameIn(scripts, id, ({ name }) => name, words.unknown),
    connection: (id: string) =>
      nameIn(connections, id, ({ label }) => label, words.unknown),
  };
}

/** What makes a Duty act, in one phrase. */
export function useTriggerText(): (trigger: DutyTrigger) => string {
  const words = useCopy(dutyWords);
  const { locale } = useI18n();
  const names = useNames();
  return (trigger) => {
    switch (trigger.kind) {
      case "cron":
        return words.cron(trigger.expression, trigger.time_zone);
      case "interval":
        return words.every(formatGap(trigger.every_seconds, locale));
      case "webhook":
        return words.trigger.webhook;
      case "workspace_event":
        return words.event(trigger.event);
      case "poll":
        return words.poll(
          names.script(trigger.script_id),
          formatGap(trigger.every_seconds, locale),
        );
    }
  };
}

/** What a Duty may do on its own, for the person who answers for it. */
export function DutyFacts({ duty }: { duty: Duty }) {
  const words = useCopy(dutyWords);
  const { locale } = useI18n();
  const names = useNames();
  const { workspace } = useWorkspace();
  const connections = useQuery(queries.connections(workspace.id));
  const triggerText = useTriggerText();
  const { trigger, task_budget_limit_nanocredits: limit } = duty;
  const facts: Fact[] = [[words.when, triggerText(trigger)]];
  if (trigger.kind === "poll" && trigger.connection_id)
    facts.push([words.reads, names.connection(trigger.connection_id)]);
  if (bringsEvents(trigger.kind))
    facts.push(
      [
        words.filter,
        duty.filter_script_id
          ? names.script(duty.filter_script_id)
          : words.noFilter,
      ],
      [
        words.coalesce,
        duty.coalesce_by_key ? words.latestPerKey : words.everyEvent,
      ],
    );
  facts.push(
    [
      words.connections,
      <Loaded key="connections" query={connections}>
        {(all) =>
          workingConnections(all)
            .map(({ label }) => label)
            .join(", ") || words.noConnections
        }
      </Loaded>,
    ],
    [words.participants, duty.initial_participants, true],
    [
      words.limit,
      limit === null
        ? words.noLimit
        : words.credits(formatCredits(limit, locale)),
    ],
  );
  return (
    <>
      <Facts items={facts} />
      {Object.keys(duty.input).length > 0 && (
        <Section title={words.input} level={3}>
          <JsonView value={duty.input} />
        </Section>
      )}
    </>
  );
}
