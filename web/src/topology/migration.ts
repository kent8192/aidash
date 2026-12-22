import type {
  EditRequest,
  Mark,
  MigrationDestination,
  MigrationMapping,
  MigrationMode,
  MigrationPlan,
  MigrationRecord,
  Snapshot,
  WorkPiece,
  WorkQueueSummary,
} from "./api.ts";
import type { Topology } from "./document.ts";
import { changesTo, emptyDocument, reapply } from "./edit-model.ts";

export const MIGRATION_MODES: readonly MigrationMode[] = [
  "automatic",
  "approval_required",
  "fixed",
];

export type MappingKind =
  | "reassign"
  | "split"
  | "combine"
  | "redistribute"
  | "retire"
  | "select_holder";

export type LineageStep = {
  migrationId: string;
  fromRevision: number;
  toRevision: number;
  status: string;
  reason: string;
  evidence?: string;
  relation: "direct_source" | "holder_selection" | "destination_holder";
  kind: MappingKind;
  sources: string[];
  selectHolder?: string;
  destinations: MigrationDestination[];
  units?: string[];
  overlapReason?: string;
  retireReason?: string;
};

export type PieceLineage = {
  pieceId: string;
  holder?: string;
  steps: LineageStep[];
};

export type MigrationVisualLink = {
  fromHolder: string;
  toHolder: string;
  kind: MappingKind;
  label: string;
  migrationId: string;
  active: boolean;
};

export type StaleMappingReport = {
  stale: boolean;
  missingSources: string[];
  reassignedSources: Array<{ id: string; from: string; to: string }>;
};

const PENDING_STATUSES = new Set([
  "proposed",
  "validated",
  "preparing",
  "ready",
  "recovering",
  "awaiting_approval",
]);

const TERMINAL_STATUSES = new Set(["completed", "aborted", "rejected"]);

const UNFINISHED_QUEUE_STATUSES = new Set([
  "pending",
  "running",
  "waiting_sign_in",
  "waiting_api_key",
  "waiting_outage",
  "needs_reconciliation",
  "fold_conflict",
]);

/** Keep only documented `{id, holder}` fields so private piece payloads never leak. */
export function sanitizeWorkPieces(pieces?: readonly WorkPiece[]): WorkPiece[] {
  if (!Array.isArray(pieces)) return [];
  const out: WorkPiece[] = [];
  for (const piece of pieces) {
    if (
      piece &&
      typeof piece.id === "string" &&
      piece.id.trim() &&
      typeof piece.holder === "string" &&
      piece.holder.trim()
    ) {
      out.push({ id: piece.id, holder: piece.holder });
    }
  }
  return out;
}

/** Normalize one migration mapping to its documented wire fields. */
export function sanitizeMapping(mapping: MigrationMapping): MigrationMapping {
  const sources = Array.isArray(mapping.sources)
    ? mapping.sources.filter(
        (s): s is string => typeof s === "string" && !!s.trim(),
      )
    : [];
  const destinations: MigrationDestination[] = Array.isArray(
    mapping.destinations,
  )
    ? mapping.destinations.map((dest) => {
        const units = Array.isArray(dest.units)
          ? dest.units.filter(
              (u): u is string => typeof u === "string" && !!u.trim(),
            )
          : [];
        return {
          holder: typeof dest.holder === "string" ? dest.holder.trim() : "",
          instruction:
            typeof dest.instruction === "string" ? dest.instruction.trim() : "",
          ...(units.length ? { units } : {}),
        };
      })
    : [];
  const units = Array.isArray(mapping.units)
    ? mapping.units.filter(
        (u): u is string => typeof u === "string" && !!u.trim(),
      )
    : [];
  const overlap =
    typeof mapping.overlap_reason === "string"
      ? mapping.overlap_reason.trim()
      : "";
  const retire =
    typeof mapping.retire_reason === "string"
      ? mapping.retire_reason.trim()
      : "";
  const selectHolder =
    typeof mapping.select_holder === "string"
      ? mapping.select_holder.trim()
      : "";
  return {
    sources,
    destinations,
    ...(units.length ? { units } : {}),
    ...(overlap ? { overlap_reason: overlap } : {}),
    ...(retire ? { retire_reason: retire } : {}),
    ...(selectHolder ? { select_holder: selectHolder } : {}),
  };
}

/** Keep only documented fields on a read migration record. */
export function sanitizeMigrationRecord(
  record: MigrationRecord,
): MigrationRecord {
  const evidence =
    typeof record.evidence === "string" && record.evidence.trim()
      ? record.evidence.trim()
      : undefined;
  return {
    id: record.id,
    reason: record.reason,
    ...(evidence ? { evidence } : {}),
    from_revision: record.from_revision,
    to_revision: record.to_revision,
    mappings: Array.isArray(record.mappings)
      ? record.mappings.map(sanitizeMapping)
      : [],
    status: record.status,
  };
}

/** Classify a mapping into split, combine, redistribute, reassign, retire, or select_holder. */
export function mappingKind(mapping: MigrationMapping): MappingKind {
  if (
    mapping.destinations.length === 0 ||
    Boolean(mapping.retire_reason?.trim())
  )
    return "retire";
  if (mapping.sources.length === 0 && Boolean(mapping.select_holder?.trim()))
    return "select_holder";
  if (mapping.sources.length === 1 && mapping.destinations.length > 1)
    return "split";
  if (mapping.sources.length > 1 && mapping.destinations.length === 1)
    return "combine";
  if (mapping.sources.length > 1 && mapping.destinations.length > 1)
    return "redistribute";
  return "reassign";
}

/** Whether a migration status is still in progress or awaiting decision. */
export function isPendingMigrationStatus(status: string): boolean {
  return PENDING_STATUSES.has(status.trim().toLowerCase());
}

/** Whether a migration status is terminal. */
export function isTerminalMigrationStatus(status: string): boolean {
  return TERMINAL_STATUSES.has(status.trim().toLowerCase());
}

/** Find the latest migration waiting for human approval under the current mode. */
export function migrationAwaitingApproval(
  migrations?: readonly MigrationRecord[],
  mode?: MigrationMode,
): MigrationRecord | undefined {
  if (!migrations?.length) return undefined;
  for (let i = migrations.length - 1; i >= 0; i--) {
    const record = migrations[i];
    const normalized = record.status.trim().toLowerCase();
    if (normalized === "awaiting_approval") return record;
    if (
      (mode === "approval_required" || mode === "fixed") &&
      (normalized === "proposed" || normalized === "validated")
    ) {
      return record;
    }
  }
  return undefined;
}

/** Compute sorted active topology revisions from live topology, pending migrations, and unfinished queue items. */
export function activeRevisions(
  currentRevision?: number,
  migrations?: readonly MigrationRecord[],
  workQueues?: readonly WorkQueueSummary[],
): number[] {
  const revisions = new Set<number>();
  if (typeof currentRevision === "number") revisions.add(currentRevision);
  for (const migration of migrations ?? []) {
    if (!isTerminalMigrationStatus(migration.status)) {
      revisions.add(migration.from_revision);
      revisions.add(migration.to_revision);
    }
  }
  for (const queue of workQueues ?? []) {
    for (const item of queue.items) {
      if (
        typeof item.revision === "number" &&
        UNFINISHED_QUEUE_STATUSES.has(item.status)
      ) {
        revisions.add(item.revision);
      }
    }
  }
  return [...revisions].sort((a, b) => a - b);
}

/** Drop a selected work piece when it is no longer in live pieces or migration sources. */
export function resolveSelectedPiece(
  pieceId: string,
  workPieces?: readonly WorkPiece[],
  migrations?: readonly MigrationRecord[],
): string {
  if (!pieceId) return "";
  const pieces = sanitizeWorkPieces(workPieces);
  if (pieces.some((piece) => piece.id === pieceId)) return pieceId;
  for (const migration of migrations ?? []) {
    for (const mapping of migration.mappings ?? []) {
      if (mapping.sources.includes(pieceId)) return pieceId;
    }
  }
  return "";
}

/** Trace a work piece across migration history from origin to current holder. */
export function tracePieceLineage(
  pieceId: string,
  workPieces?: readonly WorkPiece[],
  migrations?: readonly MigrationRecord[],
): PieceLineage | null {
  if (!pieceId) return null;
  const pieces = sanitizeWorkPieces(workPieces);
  const current = pieces.find((piece) => piece.id === pieceId);
  const holder = current?.holder;
  const ordered = [...(migrations ?? [])]
    .map(sanitizeMigrationRecord)
    .sort(
      (a, b) =>
        a.from_revision - b.from_revision || a.to_revision - b.to_revision,
    );
  const steps: LineageStep[] = [];
  for (const migration of ordered) {
    for (const mapping of migration.mappings) {
      let relation: LineageStep["relation"] | null = null;
      if (mapping.sources.includes(pieceId)) {
        relation = "direct_source";
      } else if (holder && mapping.select_holder === holder) {
        relation = "holder_selection";
      } else if (
        holder &&
        mapping.destinations.some((dest) => dest.holder === holder)
      ) {
        relation = "destination_holder";
      }
      if (!relation) continue;
      steps.push({
        migrationId: migration.id,
        fromRevision: migration.from_revision,
        toRevision: migration.to_revision,
        status: migration.status,
        reason: migration.reason,
        evidence: migration.evidence,
        relation,
        kind: mappingKind(mapping),
        sources: mapping.sources,
        selectHolder: mapping.select_holder,
        destinations: mapping.destinations,
        units: mapping.units,
        overlapReason: mapping.overlap_reason,
        retireReason: mapping.retire_reason,
      });
    }
  }
  if (!current && steps.length === 0) return null;
  return { pieceId, holder, steps };
}

/** Build graph overlay edges for migrations whose source and destination holders exist in the displayed topology. */
export function migrationVisualLinks(
  doc: Topology,
  workPieces?: readonly WorkPiece[],
  migrations?: readonly MigrationRecord[],
  selectedPieceId?: string,
): MigrationVisualLink[] {
  if (!migrations?.length) return [];
  const participantSet = new Set(doc.participants.map((p) => p.id));
  const holderByPiece = new Map(
    sanitizeWorkPieces(workPieces).map((piece) => [piece.id, piece.holder]),
  );
  const ordered = [...migrations].map(sanitizeMigrationRecord);
  const targets = selectedPieceId
    ? ordered.filter((migration) =>
        migration.mappings.some((mapping) =>
          mapping.sources.includes(selectedPieceId),
        ),
      )
    : (() => {
        const pending = ordered.filter((m) =>
          isPendingMigrationStatus(m.status),
        );
        return pending.length ? pending : [ordered[ordered.length - 1]];
      })();

  const links: MigrationVisualLink[] = [];
  for (const migration of targets) {
    const active = isPendingMigrationStatus(migration.status);
    for (const mapping of migration.mappings) {
      if (selectedPieceId && !mapping.sources.includes(selectedPieceId))
        continue;
      const sourceHolders = new Set<string>();
      for (const source of mapping.sources) {
        const holder = holderByPiece.get(source);
        if (holder && participantSet.has(holder)) sourceHolders.add(holder);
      }
      if (
        mapping.sources.length === 0 &&
        mapping.select_holder &&
        participantSet.has(mapping.select_holder)
      ) {
        sourceHolders.add(mapping.select_holder);
      }
      const kind = mappingKind(mapping);
      const sourceLabel = mapping.sources.length
        ? mapping.sources.join(", ")
        : (mapping.select_holder ?? "");
      for (const fromHolder of sourceHolders) {
        for (const dest of mapping.destinations) {
          if (!participantSet.has(dest.holder)) continue;
          links.push({
            fromHolder,
            toHolder: dest.holder,
            kind,
            label: `${sourceLabel} → ${dest.holder}`,
            migrationId: migration.id,
            active,
          });
        }
      }
    }
  }
  return links;
}

/** Compare participants between two topology snapshots (added, removed, continued). */
export function participantChanges(
  before?: Topology,
  after?: Topology,
): { added: string[]; removed: string[]; continued: string[] } {
  const prevIds = new Set((before?.participants ?? []).map((p) => p.id));
  const nextIds = new Set((after?.participants ?? []).map((p) => p.id));
  const added: string[] = [];
  const continued: string[] = [];
  const removed: string[] = [];
  for (const id of nextIds) {
    if (prevIds.has(id)) continued.push(id);
    else added.push(id);
  }
  for (const id of prevIds) {
    if (!nextIds.has(id)) removed.push(id);
  }
  return { added, removed, continued };
}

/** Compare migration mode and records across consecutive replay snapshots. */
export function migrationDiff(
  prevSnapshot: Snapshot,
  nextSnapshot: Snapshot,
  mark?: Mark,
): {
  modeChanged: { from?: MigrationMode; to?: MigrationMode } | null;
  migrations: Array<{ record: MigrationRecord; prevStatus?: string }>;
} {
  const modeChanged =
    prevSnapshot.migration_mode !== nextSnapshot.migration_mode
      ? { from: prevSnapshot.migration_mode, to: nextSnapshot.migration_mode }
      : null;

  const prevById = new Map(
    (prevSnapshot.migrations ?? []).map((m) => [
      m.id,
      sanitizeMigrationRecord(m),
    ]),
  );
  const changed: Array<{ record: MigrationRecord; prevStatus?: string }> = [];
  const seen = new Set<string>();

  for (const raw of nextSnapshot.migrations ?? []) {
    const record = sanitizeMigrationRecord(raw);
    seen.add(record.id);
    const prev = prevById.get(record.id);
    if (!prev || JSON.stringify(prev) !== JSON.stringify(record)) {
      changed.push({ record, prevStatus: prev?.status });
    }
  }
  if (mark?.migration && !seen.has(mark.migration.id)) {
    const record = sanitizeMigrationRecord(mark.migration);
    const prev = prevById.get(record.id);
    changed.push({ record, prevStatus: prev?.status });
  }
  return { modeChanged, migrations: changed };
}

/** Parse comma-separated atomic unit identifiers. */
export function parseUnits(raw: string): string[] {
  const seen = new Set<string>();
  const out: string[] = [];
  for (const part of raw.split(",")) {
    const trimmed = part.trim();
    if (trimmed && !seen.has(trimmed)) {
      seen.add(trimmed);
      out.push(trimmed);
    }
  }
  return out;
}

/** Format atomic unit identifiers for editing. */
export function formatUnits(units?: readonly string[]): string {
  return (units ?? []).join(", ");
}

/** Create a fresh migration draft, optionally pre-populated from an existing migration record. */
export function createDraftMigration(
  fromRecord?: MigrationRecord | null,
): MigrationPlan {
  const id = crypto.randomUUID();
  if (!fromRecord) {
    return { id, reason: "", evidence: "", mappings: [] };
  }
  return {
    id,
    reason: fromRecord.reason,
    evidence: fromRecord.evidence ?? "",
    mappings: fromRecord.mappings.map(sanitizeMapping),
  };
}

/** Normalize a draft migration plan for submission on the wire. */
export function buildMigrationPlan(draft: MigrationPlan): MigrationPlan {
  return {
    id: draft.id.trim() || crypto.randomUUID(),
    reason: draft.reason.trim(),
    evidence: draft.evidence.trim(),
    mappings: draft.mappings.map(sanitizeMapping),
  };
}

/** Detect stale source piece IDs or reassigned holders when live work_pieces changed. */
export function detectStaleMappings(
  draft: MigrationPlan | null | undefined,
  prevWorkPieces: readonly WorkPiece[],
  latestWorkPieces: readonly WorkPiece[],
): StaleMappingReport {
  if (!draft?.mappings.length) {
    return { stale: false, missingSources: [], reassignedSources: [] };
  }
  const prevHolders = new Map(
    sanitizeWorkPieces(prevWorkPieces).map((p) => [p.id, p.holder]),
  );
  const latestHolders = new Map(
    sanitizeWorkPieces(latestWorkPieces).map((p) => [p.id, p.holder]),
  );
  const missingSources = new Set<string>();
  const reassignedSources = new Map<
    string,
    { id: string; from: string; to: string }
  >();

  for (const mapping of draft.mappings) {
    for (const source of mapping.sources) {
      const nextHolder = latestHolders.get(source);
      if (!nextHolder) {
        missingSources.add(source);
      } else {
        const oldHolder = prevHolders.get(source);
        if (oldHolder && oldHolder !== nextHolder) {
          reassignedSources.set(source, {
            id: source,
            from: oldHolder,
            to: nextHolder,
          });
        }
      }
    }
  }
  return {
    stale: missingSources.size > 0 || reassignedSources.size > 0,
    missingSources: [...missingSources],
    reassignedSources: [...reassignedSources.values()],
  };
}

/** Validate a migration draft against live work_pieces, destination topology participants, and ADR 0213 rules. */
export function validateMigrationDraft(
  draft: MigrationPlan,
  workPieces: readonly WorkPiece[],
  targetDoc: Topology,
  options?: { requireApproval?: boolean; approved?: boolean },
): string[] {
  const errors: string[] = [];
  const plan = buildMigrationPlan(draft);
  const knownPieces = new Map(
    sanitizeWorkPieces(workPieces).map((p) => [p.id, p.holder]),
  );
  const knownParticipants = new Set(targetDoc.participants.map((p) => p.id));

  if (!plan.reason) {
    errors.push("Provide an explicit migration reason.");
  }
  if (!plan.mappings.length) {
    errors.push("Add at least one migration mapping.");
  }

  plan.mappings.forEach((mapping, index) => {
    const prefix = `Mapping ${index + 1}`;
    if (mapping.sources.length === 0) {
      if (!mapping.select_holder) {
        errors.push(
          `${prefix}: Select at least one source work piece or specify select_holder.`,
        );
      }
    } else if (mapping.select_holder) {
      errors.push(
        `${prefix}: Use either source work pieces or select_holder, not both.`,
      );
    }
    for (const source of mapping.sources) {
      if (!knownPieces.has(source)) {
        errors.push(
          `${prefix}: Source work piece ${source} is stale or not present in live work_pieces.`,
        );
      }
    }
    if (mapping.destinations.length === 0) {
      if (!mapping.retire_reason) {
        errors.push(
          `${prefix}: Retiring work without destinations requires a retire_reason.`,
        );
      }
    } else {
      const unitOwners = new Map<string, number>();
      const coveredUnits = new Set<string>();
      mapping.destinations.forEach((dest, destIndex) => {
        const destPrefix = `${prefix} destination ${destIndex + 1}`;
        if (!dest.holder || !knownParticipants.has(dest.holder)) {
          errors.push(
            `${destPrefix}: Choose a valid destination participant holder.`,
          );
        }
        if (!dest.instruction) {
          errors.push(`${destPrefix}: Provide handoff instructions.`);
        }
        for (const unit of dest.units ?? []) {
          coveredUnits.add(unit);
          unitOwners.set(unit, (unitOwners.get(unit) ?? 0) + 1);
        }
      });
      const overlapping = [...unitOwners.entries()]
        .filter(([, count]) => count > 1)
        .map(([unit]) => unit);
      if (overlapping.length > 0 && !mapping.overlap_reason) {
        errors.push(
          `${prefix}: Overlapping units (${overlapping.join(", ")}) require an overlap_reason.`,
        );
      }
      if (mapping.units?.length && coveredUnits.size > 0) {
        const uncovered = mapping.units.filter(
          (unit) => !coveredUnits.has(unit),
        );
        if (uncovered.length > 0) {
          errors.push(
            `${prefix}: Destination units leave source units uncovered (${uncovered.join(", ")}).`,
          );
        }
      }
    }
  });

  if (options?.requireApproval && !options?.approved) {
    errors.push("Human confirmation is required for this migration.");
  }

  return errors;
}

export type BuildProposalInput = {
  baseRevision: number;
  baseDoc: Topology;
  editedDoc: Topology;
  reason: string;
  baseMigrationMode?: MigrationMode;
  nextMigrationMode?: MigrationMode;
  draftMigration?: MigrationPlan | null;
  approveMigration?: boolean;
  workPieces: readonly WorkPiece[];
  requireApproval?: boolean;
  summaryFormatter?: (change: import("./edit-model").Change) => string;
};

export type BuildProposalResult =
  | { ok: true; request: EditRequest }
  | { ok: false; code: "no_changes" | "validation"; errors: string[] };

/** Validate and assemble the EditRequest payload for the existing /requests route. */
export function buildEditProposal(
  input: BuildProposalInput,
): BuildProposalResult {
  const trimmedReason = input.reason.trim();
  if (!trimmedReason) {
    return {
      ok: false,
      code: "validation",
      errors: ["Provide a reason for the request."],
    };
  }
  const changes = changesTo(input.baseDoc, input.editedDoc);
  const modeChanged =
    input.nextMigrationMode !== undefined &&
    input.nextMigrationMode !== input.baseMigrationMode;
  const draft = input.draftMigration ?? null;
  const hasMigration = Boolean(
    draft &&
      (draft.mappings.length > 0 ||
        draft.reason.trim() ||
        draft.evidence.trim()),
  );
  const approved = input.approveMigration === true;

  if (!changes.length && !modeChanged && !hasMigration && !approved) {
    return { ok: false, code: "no_changes", errors: [] };
  }

  let migration: MigrationPlan | undefined;
  if (hasMigration && draft) {
    const errors = validateMigrationDraft(
      draft,
      input.workPieces,
      input.editedDoc,
      {
        requireApproval: input.requireApproval,
        approved,
      },
    );
    if (errors.length) {
      return { ok: false, code: "validation", errors };
    }
    migration = buildMigrationPlan(draft);
  }

  const summaryParts = changes.map((change) =>
    input.summaryFormatter
      ? input.summaryFormatter(change)
      : change.path.split("/").filter(Boolean).join(" › "),
  );
  if (modeChanged && input.nextMigrationMode) {
    summaryParts.push(`migration_mode › ${input.nextMigrationMode}`);
  }
  if (migration) {
    summaryParts.push(
      `migration (${migration.mappings.length}) › ${migration.reason}`,
    );
  }
  if (approved) {
    summaryParts.push("migration › approved");
  }

  const request: EditRequest = {
    expected_revision: input.baseRevision,
    document: input.editedDoc,
    reason: trimmedReason,
    summary: summaryParts.join("\n"),
    changes,
    ...(migration ? { migration } : {}),
    ...(modeChanged && input.nextMigrationMode
      ? { migration_mode: input.nextMigrationMode }
      : {}),
    ...(approved ? { approve_migration: true } : {}),
  };
  return { ok: true, request };
}

export type ReconcileResult = {
  changed: boolean;
  nextBase: Snapshot["topology"];
  nextDoc: Topology;
  nextWorkPieces: WorkPiece[];
  nextMigrationMode: MigrationMode | undefined;
  nextMigrations: MigrationRecord[];
  staleReport: StaleMappingReport;
  resetApproval: boolean;
};

/** Reconcile local editor state against a newer server Snapshot without losing draft mappings or keeping stale approvals. */
export function reconcileConcurrentUpdate(params: {
  base: Snapshot["topology"];
  baseWorkPieces: readonly WorkPiece[];
  baseMigrationMode?: MigrationMode;
  baseMigrations?: readonly MigrationRecord[];
  editedDoc: Topology;
  draftMigration?: MigrationPlan | null;
  latest: Snapshot;
}): ReconcileResult {
  const latestRevision = params.latest.topology?.revision ?? 0;
  const baseRevision = params.base?.revision ?? 0;
  const latestPieces = sanitizeWorkPieces(params.latest.work_pieces);
  const prevPieces = sanitizeWorkPieces(params.baseWorkPieces);
  const latestMigrations = (params.latest.migrations ?? []).map(
    sanitizeMigrationRecord,
  );
  const prevMigrations = (params.baseMigrations ?? []).map(
    sanitizeMigrationRecord,
  );
  const revisionChanged = latestRevision !== baseRevision;
  const piecesChanged =
    JSON.stringify(prevPieces) !== JSON.stringify(latestPieces);
  const modeChanged = params.latest.migration_mode !== params.baseMigrationMode;
  const migrationsChanged =
    JSON.stringify(prevMigrations) !== JSON.stringify(latestMigrations);

  if (
    !revisionChanged &&
    !piecesChanged &&
    !modeChanged &&
    !migrationsChanged
  ) {
    return {
      changed: false,
      nextBase: params.base,
      nextDoc: params.editedDoc,
      nextWorkPieces: prevPieces,
      nextMigrationMode: params.baseMigrationMode,
      nextMigrations: latestMigrations,
      staleReport: { stale: false, missingSources: [], reassignedSources: [] },
      resetApproval: false,
    };
  }

  const nextDoc = revisionChanged
    ? (reapply(
        params.base?.document ?? emptyDocument,
        params.editedDoc,
        params.latest.topology?.document ?? emptyDocument,
      ) as Topology)
    : params.editedDoc;
  const staleReport = detectStaleMappings(
    params.draftMigration,
    prevPieces,
    latestPieces,
  );
  return {
    changed: true,
    nextBase: params.latest.topology,
    nextDoc,
    nextWorkPieces: latestPieces,
    nextMigrationMode: params.latest.migration_mode,
    nextMigrations: latestMigrations,
    staleReport,
    resetApproval: true,
  };
}
