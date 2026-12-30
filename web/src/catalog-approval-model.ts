import type {
  RegistryVersion,
  RequestCatalogApprovalInput,
  WithdrawalImpact,
} from "./generated/models";

/** Where one version of the Tenant's Registry stands for Catalog Approval. */
export type ApprovalState = "builtin" | "approved" | "withdrawn" | "unapproved";

/** Who may use an approved version on its Node (ADR 0029, ADR 0095). */
export type Restriction = { subjects: string[]; groups: string[] };

const names = (values: readonly string[]) => [...values].sort();

/** A new restriction, or clearing one, is a visible new approval revision. */
export function restrictionRequest(
  restriction: Restriction | null | undefined,
): Restriction | undefined {
  if (restriction === undefined) return undefined;
  if (restriction === null) return { subjects: [], groups: [] };
  return {
    subjects: names(restriction.subjects),
    groups: names(restriction.groups),
  };
}

export function restrictionLabel(
  restriction: Restriction | null | undefined,
): string {
  if (
    !restriction ||
    (restriction.subjects.length === 0 && restriction.groups.length === 0)
  ) {
    return "";
  }
  return [...names(restriction.subjects), ...names(restriction.groups)].join(
    ", ",
  );
}

export function approvalState(version: RegistryVersion): ApprovalState {
  if (!version.needs_approval) return "builtin";
  if (!version.approval) return "unapproved";
  return version.approval.enabled ? "approved" : "withdrawn";
}

export function compareVersions(left: string, right: string): number {
  return left.localeCompare(right, "en", { numeric: true });
}

/** The groups of the subject of the latest approved earlier version of the
 *  same agent, which a new version's approval starts from. */
export function earlierAgentGroups(
  target: RegistryVersion,
  versions: readonly RegistryVersion[],
): string[] | undefined {
  let latest: RegistryVersion | undefined;
  for (const version of versions) {
    if (
      version.entry.kind !== "agent" ||
      version.entry.id !== target.entry.id ||
      !version.subject ||
      approvalState(version) !== "approved" ||
      compareVersions(version.entry.version, target.entry.version) >= 0
    )
      continue;
    if (
      !latest ||
      compareVersions(version.entry.version, latest.entry.version) > 0
    )
      latest = version;
  }
  return latest?.subject?.groups;
}

/** The groups the server gives a new agent subject when a request names none. */
export function defaultAgentGroups(assignable: readonly string[]): string[] {
  return assignable.includes("members") ? ["members"] : [];
}

/** What an approval sends as `groups`: nothing when the default applies, so
 *  the approval needs no `subject.group.update`. */
export function requestedGroups(
  chosen: readonly string[],
  assignable: readonly string[],
): string[] | undefined {
  const fallback = defaultAgentGroups(assignable);
  return chosen.length === fallback.length &&
    chosen.every((group) => fallback.includes(group))
    ? undefined
    : [...chosen].sort();
}

export function approvalRequest(
  version: RegistryVersion,
  enabled: boolean,
  groups?: string[],
  restriction?: Restriction | null,
  providerWarningAcknowledged = false,
): RequestCatalogApprovalInput {
  const named = restrictionRequest(restriction);
  return {
    entry: { id: version.entry.id, version: version.entry.version },
    enabled,
    expected_revision: version.approval?.revision ?? 0,
    ...(groups ? { groups } : {}),
    ...(enabled && version.provider_warning && providerWarningAcknowledged
      ? { provider_warning_acknowledged: true }
      : {}),
    ...(named ? { restriction: named } : {}),
  };
}

/** Whether withdrawing an approval stops nothing: no approved Agent depends on
 *  it and no Run of one is in flight (#540). Runs that only read it go on (#769). */
export function withdrawalHasNoImpact(impact: WithdrawalImpact): boolean {
  return impact.agents.length === 0 && impact.running_runs === 0;
}

/** The Agents a withdrawal stops from starting, as `id@version` labels in a
 *  stable order. */
export function withdrawalAgentLabels(impact: WithdrawalImpact): string[] {
  return impact.agents
    .map((agent) => `${agent.id}@${agent.version}`)
    .sort((left, right) => left.localeCompare(right));
}
