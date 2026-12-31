import type {
  Plugin,
  PluginComponent,
  PluginTrial,
  TrialCall,
} from "../api/types.ts";
import { parseJson } from "../json.ts";

export type TestVerdict = "untested" | "passed" | "failed";
/**
 * What the last test of this copy showed. One missing or skipped part that the
 * workflow needs fails it, even when the rest of the package loaded; a test of
 * another copy shows nothing about this one.
 */
export const verdictOf = ({
  last_check: check,
  package: { digest },
}: Plugin): TestVerdict => {
  if (check?.digest !== digest) return "untested";
  return check.problems.length === 0 ? "passed" : "failed";
};
/**
 * Whether the person can confirm to save and enable this copy. No verdict does
 * that for them; without a passing test they first say that they know.
 */
export const mayEnable = (plugin: Plugin, acknowledged: boolean): boolean => {
  return verdictOf(plugin) === "passed" || acknowledged;
};

/** Everything the package declares, the parts that were skipped included. */
export const declaredComponents = ({
  package: { skills, servers, findings },
}: Plugin): PluginComponent[] => {
  return [
    ...skills.map((skill) => ({ skill })),
    ...Object.keys(servers).map((server) => ({ server })),
    ...findings
      .filter((finding) => finding.outcome === "skipped")
      .map((finding) => finding.component),
  ];
};
export const serversOf = (components: PluginComponent[]): string[] => {
  return components.flatMap((component) =>
    typeof component === "object" && "server" in component
      ? [component.server]
      : [],
  );
};
/** A call as the person typed it; without a tool there is nothing to try. */
export type TrialDraft = { server: string; tool: string; arguments: string };
/**
 * The test to ask for, once every call in it has JSON arguments. Calls to
 * servers the workflow does without fall away.
 */
export const trialOf = (
  components: PluginComponent[],
  drafts: TrialDraft[],
): PluginTrial | undefined => {
  const servers = serversOf(components);
  const calls: TrialCall[] = [];
  for (const draft of drafts) {
    const tool = draft.tool.trim();
    if (!tool || !servers.includes(draft.server)) continue;
    const given = parseJson(draft.arguments);
    if (given === undefined) return undefined;
    calls.push({ server: draft.server, tool, arguments: given });
  }
  return { components, calls };
};

/** An Artifact version of a Task to bring in, as an address can name it. */
export type PluginSearch = {
  workspace?: string;
  task?: string;
  artifact?: string;
  version?: number;
};
export const pluginSearch = (search: Record<string, unknown>): PluginSearch => {
  const { workspace, task, artifact, version } = search;
  return typeof workspace === "string" &&
    typeof task === "string" &&
    typeof artifact === "string" &&
    typeof version === "number" &&
    Number.isInteger(version)
    ? { workspace, task, artifact, version }
    : {};
};

/** A name in a GitHub path; `.` and `..` would lead to another directory. */
const NAME = String.raw`(?!\.\.?(?:/|$))[\w.-]+`;
const PINNED = new RegExp(
  `^https://github\\.com/${NAME}/${NAME}/tree/[0-9a-f]{40}(?:/${NAME})*$`,
);
/** A GitHub source must name a commit, or the package could change later. */
export const isPinnedGithubUrl = (value: string): boolean => {
  return PINNED.test(value);
};
