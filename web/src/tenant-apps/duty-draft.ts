/** The Duty an app's template makes, as the server filled it in, and the words
 *  the confirmation shows for when it runs (#1658 decision 31). */
import {
  clockSummary,
  triggerSummary,
  type Script,
  type Trigger,
  type Watcher,
} from "../duties-model.ts";
import type { BridgeOpenMessage } from "./model";

export type DutyDraftRequest = {
  template_id: string;
  node: string;
  params: Record<string, string>;
};

/** A Duty Trigger the template sets up. */
export type DraftTrigger = { while_busy?: string } & (
  | { kind: "duty_completed"; source_duty_id: string }
  | { kind: "topic"; node: string; topic: string }
  | { kind: "data_change"; node: string; collection: string }
  | { kind: "node_event"; from_node?: string }
);

export type DutyDraft = {
  template_id: string;
  template_version: string;
  /** Names everything the draft says; the server refuses any other draft. */
  digest: string;
  name: string;
  description: string;
  node: string;
  definition: {
    title: string;
    mission: string;
    procedure?: string;
    trigger?: Trigger | null;
    watcher?: Watcher | null;
    router?: Script | null;
    router_tool?: string | null;
    watcher_tool?: string | null;
    allowed_script_tools?: string[];
  };
  triggers: DraftTrigger[];
};

/** The blanks an app filled in. The Node is named beside them, as every
 *  template has it. */
export function draftRequest(
  message: BridgeOpenMessage,
  node: string,
): DutyDraftRequest {
  const { node: itemNode, ...params } = message.params ?? {};
  return { template_id: message.id, node: itemNode || node, params };
}

/** The code the Duty runs without a model, and the Script tools it may call. */
export function programs({ definition }: DutyDraft): {
  code: { role: "router" | "watcher"; script: Script }[];
  tools: string[];
} {
  const { router, watcher } = definition;
  return {
    code: [
      ...(router ? [{ role: "router" as const, script: router }] : []),
      ...(watcher?.script
        ? [{ role: "watcher" as const, script: watcher.script }]
        : []),
    ],
    tools: [
      ...new Set(
        [
          definition.router_tool,
          definition.watcher_tool,
          ...(definition.allowed_script_tools ?? []),
        ].filter((tool): tool is string => Boolean(tool)),
      ),
    ],
  };
}

/** When the Duty runs, one line each. Triggers of one kind that differ only
 *  in what they wait for are counted, since a person reads no ids. */
export function whenLines(draft: DutyDraft, ja: boolean): string[] {
  const lines: string[] = [];
  const { trigger, watcher } = draft.definition;
  if (trigger)
    lines.push(
      trigger.kind === "cron"
        ? clockSummary(trigger, ja)
        : triggerSummary(trigger, ja),
    );
  if (watcher) {
    const when = watcher.cron
      ? clockSummary(watcher.cron, ja)
      : triggerSummary(
          { kind: "interval", every_seconds: watcher.every_seconds },
          ja,
        );
    lines.push(ja ? `${when}に確認` : `checks ${when}`);
  }
  const completed = draft.triggers.filter(
    (value) => value.kind === "duty_completed",
  ).length;
  if (completed)
    lines.push(
      ja
        ? `ほかの職務（${completed}件）のタスクが終わったとき`
        : `when a Task of ${completed === 1 ? "another Duty" : `${completed} other Duties`} ends`,
    );
  for (const value of draft.triggers)
    if (value.kind === "topic")
      lines.push(
        ja
          ? `${value.node} のアプリやスクリプトから「${value.topic}」の知らせが届いたとき`
          : `when an app or a script in ${value.node} sends the event "${value.topic}"`,
      );
  const collections = [
    ...new Set(
      draft.triggers.flatMap((value) =>
        value.kind === "data_change"
          ? [`${value.collection} (${value.node})`]
          : [],
      ),
    ),
  ];
  if (collections.length)
    lines.push(
      ja
        ? `${collections.join("、")} のデータが変わったとき`
        : `when data in ${collections.join(", ")} changes`,
    );
  for (const value of draft.triggers)
    if (value.kind === "node_event")
      lines.push(
        ja
          ? `${value.from_node ?? "どの Node でも、そこ"}から知らせが届いたとき`
          : `when ${value.from_node ?? "any Node"} sends it an event`,
      );
  return lines;
}
