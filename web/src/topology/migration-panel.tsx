import { useState } from "react";
import { useI18n } from "../ui";
import type {
  MigrationDestination,
  MigrationMapping,
  MigrationMode,
  MigrationPlan,
  MigrationRecord,
  WorkPiece,
  WorkQueueSummary,
} from "./api";
import type { Member } from "./document";
import {
  MIGRATION_MODES,
  activeRevisions,
  createDraftMigration,
  formatUnits,
  isPendingMigrationStatus,
  mappingKind,
  migrationAwaitingApproval,
  parseUnits,
  resolveSelectedPiece,
  sanitizeMigrationRecord,
  sanitizeWorkPieces,
  tracePieceLineage,
  type MappingKind,
} from "./migration";

const inputStyle = "w-full rounded border bg-surface px-2 py-1 text-xs";

export function useMigrationLabels() {
  const { local } = useI18n();
  const modeLabel = (mode: MigrationMode) => {
    switch (mode) {
      case "automatic":
        return local({ en: "Automatic", ja: "自動" });
      case "approval_required":
        return local({ en: "Approval required", ja: "承認必須" });
      case "fixed":
        return local({ en: "Fixed", ja: "固定" });
    }
  };
  const statusLabel = (status: string) => {
    switch (status.trim().toLowerCase()) {
      case "proposed":
        return local({ en: "Proposed", ja: "提案済み" });
      case "validated":
        return local({ en: "Validated", ja: "検証済み" });
      case "preparing":
        return local({ en: "Preparing", ja: "準備中" });
      case "ready":
        return local({ en: "Ready", ja: "準備完了" });
      case "aborted":
        return local({ en: "Aborted", ja: "中止" });
      case "committed":
        return local({ en: "Committed", ja: "確定済み" });
      case "recovering":
        return local({ en: "Recovering", ja: "復旧中" });
      case "completed":
        return local({ en: "Completed", ja: "完了" });
      case "awaiting_approval":
        return local({ en: "Awaiting approval", ja: "承認待ち" });
      case "rejected":
        return local({ en: "Rejected", ja: "却下" });
      default:
        return status;
    }
  };
  const kindLabel = (kind: MappingKind) => {
    switch (kind) {
      case "split":
        return local({ en: "Split", ja: "分割" });
      case "combine":
        return local({ en: "Combine", ja: "統合" });
      case "redistribute":
        return local({ en: "Redistribute", ja: "再配分" });
      case "retire":
        return local({ en: "Retire", ja: "廃止" });
      case "select_holder":
        return local({ en: "Select by holder", ja: "保持者で選択" });
      case "reassign":
        return local({ en: "Reassign", ja: "引き継ぎ" });
    }
  };
  return { local, modeLabel, statusLabel, kindLabel };
}

export function MigrationModeBadge({ mode }: { mode: MigrationMode }) {
  const { local, modeLabel } = useMigrationLabels();
  return (
    <span className="rounded border px-1.5 py-0.5 text-xs">
      {`${local({ en: "Migration mode", ja: "移行モード" })}: ${modeLabel(mode)}`}
    </span>
  );
}

function MappingRow({
  mapping,
  onSelectPiece,
}: {
  mapping: MigrationMapping;
  onSelectPiece?: (pieceId: string) => void;
}) {
  const { local, kindLabel } = useMigrationLabels();
  const kind = mappingKind(mapping);
  return (
    <li className="space-y-1 rounded border border-border/70 p-2 text-xs">
      <div className="flex flex-wrap items-center gap-1.5">
        <span className="rounded border px-1 font-medium">
          {kindLabel(kind)}
        </span>
        {mapping.sources.length > 0 ? (
          <span className="flex flex-wrap items-center gap-1">
            <span className="text-muted-foreground">
              {local({ en: "Sources", ja: "移行元" })}:
            </span>
            {mapping.sources.map((source) =>
              onSelectPiece ? (
                <button
                  key={source}
                  type="button"
                  className="rounded border px-1 font-mono underline hover:border-primary"
                  onClick={() => onSelectPiece(source)}
                >
                  {source}
                </button>
              ) : (
                <code key={source} className="rounded border px-1">
                  {source}
                </code>
              ),
            )}
          </span>
        ) : (
          mapping.select_holder && (
            <span>
              <span className="text-muted-foreground">
                {local({ en: "Select holder", ja: "対象保持者" })}:
              </span>{" "}
              <code className="font-mono">{mapping.select_holder}</code>
            </span>
          )
        )}
        {mapping.units && mapping.units.length > 0 && (
          <span className="text-muted-foreground">
            · {local({ en: "Units", ja: "単位" })}:{" "}
            <code className="font-mono">{mapping.units.join(", ")}</code>
          </span>
        )}
      </div>
      {mapping.destinations.length > 0 && (
        <ul className="space-y-0.5 pl-2">
          {mapping.destinations.map((dest, index) => (
            <li
              key={`${dest.holder}-${index}`}
              className="flex flex-wrap gap-1.5"
            >
              <span>→</span>
              <strong className="font-mono">{dest.holder}</strong>
              <span className="text-muted-foreground">{dest.instruction}</span>
              {dest.units && dest.units.length > 0 && (
                <span className="font-mono text-muted-foreground">
                  [{dest.units.join(", ")}]
                </span>
              )}
            </li>
          ))}
        </ul>
      )}
      {mapping.overlap_reason && (
        <p className="text-muted-foreground">
          {local({ en: "Overlap reason", ja: "重複理由" })}:{" "}
          {mapping.overlap_reason}
        </p>
      )}
      {mapping.retire_reason && (
        <p className="text-destructive">
          {local({ en: "Retire reason", ja: "廃止理由" })}:{" "}
          {mapping.retire_reason}
        </p>
      )}
    </li>
  );
}

export function MigrationCard({
  record,
  prevStatus,
  onSelectPiece,
}: {
  record: MigrationRecord;
  prevStatus?: string;
  onSelectPiece?: (pieceId: string) => void;
}) {
  const { local, statusLabel } = useMigrationLabels();
  const safe = sanitizeMigrationRecord(record);
  const failed = safe.status.trim().toLowerCase() === "aborted";
  const pending = isPendingMigrationStatus(safe.status);
  return (
    <article
      className={
        "space-y-1.5 rounded border p-2 text-xs " +
        (failed
          ? "border-destructive/60 bg-destructive/5"
          : pending
            ? "border-primary/60 bg-accent/20"
            : "border-border")
      }
    >
      <div className="flex flex-wrap items-center gap-2">
        <code className="font-mono font-medium">{safe.id}</code>
        <span>
          {local({ en: "Revisions", ja: "リビジョン" })}: {safe.from_revision} →{" "}
          {safe.to_revision}
        </span>
        <span className="rounded border px-1 font-medium">
          {prevStatus && prevStatus !== safe.status
            ? `${statusLabel(prevStatus)} → ${statusLabel(safe.status)}`
            : statusLabel(safe.status)}
        </span>
      </div>
      <p>
        <span className="text-muted-foreground">
          {local({ en: "Reason", ja: "理由" })}:
        </span>{" "}
        {safe.reason}
      </p>
      {safe.evidence && (
        <p className="text-muted-foreground">
          {local({ en: "Evidence", ja: "根拠" })}: {safe.evidence}
        </p>
      )}
      {safe.mappings.length > 0 && (
        <ul className="space-y-1">
          {safe.mappings.map((mapping, idx) => (
            <MappingRow
              key={idx}
              mapping={mapping}
              onSelectPiece={onSelectPiece}
            />
          ))}
        </ul>
      )}
    </article>
  );
}

export function MigrationHistorySection({
  topologyRevision,
  migrations,
  workPieces,
  workQueues,
  selectedPieceId,
  onSelectPiece,
}: {
  topologyRevision?: number;
  migrations?: readonly MigrationRecord[];
  workPieces?: readonly WorkPiece[];
  workQueues?: readonly WorkQueueSummary[];
  selectedPieceId?: string;
  onSelectPiece?: (pieceId: string) => void;
}) {
  const { t } = useI18n();
  const { local, statusLabel, kindLabel } = useMigrationLabels();
  const [internalSelected, setInternalSelected] = useState("");
  const activePieceId = selectedPieceId ?? internalSelected;
  const setPieceId = onSelectPiece ?? setInternalSelected;

  const safePieces = sanitizeWorkPieces(workPieces);
  const safeMigrations = (migrations ?? []).map(sanitizeMigrationRecord);
  const selected = resolveSelectedPiece(
    activePieceId,
    safePieces,
    safeMigrations,
  );
  const lineage = selected
    ? tracePieceLineage(selected, safePieces, safeMigrations)
    : null;
  const revisions = activeRevisions(
    topologyRevision,
    safeMigrations,
    workQueues,
  );

  if (!safePieces.length && !safeMigrations.length && revisions.length <= 1) {
    return null;
  }

  return (
    <section
      aria-label={local({
        en: "Work pieces and migrations",
        ja: "作業片と移行履歴",
      })}
      className="space-y-2 rounded border p-3 text-xs"
    >
      {revisions.length > 1 && (
        <p className="text-muted-foreground">
          {local({ en: "Active revisions", ja: "稼働中リビジョン" })}:{" "}
          {revisions.join(", ")}
        </p>
      )}
      {safePieces.length > 0 && (
        <div className="space-y-1">
          <p className="font-medium">
            {local({ en: "Work pieces", ja: "作業片" })}
          </p>
          <ul
            aria-label={local({ en: "Work pieces", ja: "作業片" })}
            className="flex flex-wrap gap-1.5"
          >
            {safePieces.map((piece) => {
              const active = selected === piece.id;
              return (
                <li key={piece.id}>
                  <button
                    type="button"
                    aria-pressed={active}
                    className={
                      "rounded border px-1.5 py-0.5 font-mono " +
                      (active
                        ? "border-primary bg-primary/10 text-primary"
                        : "border-border hover:border-primary")
                    }
                    onClick={() => setPieceId(active ? "" : piece.id)}
                  >
                    {`${piece.id} · ${piece.holder}`}
                  </button>
                </li>
              );
            })}
          </ul>
        </div>
      )}
      {lineage && (
        <div
          role="region"
          aria-label={
            local({ en: "Piece lineage", ja: "作業片の来歴" }) +
            " · " +
            lineage.pieceId
          }
          className="space-y-1 rounded border bg-muted/20 p-2"
        >
          <div className="flex flex-wrap items-center justify-between gap-2">
            <p className="font-medium">
              {local({ en: "Source lineage", ja: "引き継ぎ来歴" })} ·{" "}
              <code className="font-mono">{lineage.pieceId}</code>
              {lineage.holder && ` → ${lineage.holder}`}
            </p>
            <button
              type="button"
              className="rounded border px-1.5 py-0.5"
              onClick={() => setPieceId("")}
            >
              {t("close")}
            </button>
          </div>
          {lineage.steps.length === 0 ? (
            <p className="text-muted-foreground">
              {local({
                en: "No recorded migration steps for this piece yet.",
                ja: "この作業片の移行履歴はまだありません。",
              })}
            </p>
          ) : (
            <ol className="space-y-1">
              {lineage.steps.map((step, idx) => (
                <li
                  key={`${step.migrationId}-${idx}`}
                  className="space-y-0.5 rounded border border-border/70 p-1.5"
                >
                  <div className="flex flex-wrap items-center gap-1.5">
                    <code className="font-mono">{step.migrationId}</code>
                    <span>
                      r{step.fromRevision} → r{step.toRevision}
                    </span>
                    <span className="rounded border px-1">
                      {statusLabel(step.status)}
                    </span>
                    <span className="rounded border px-1">
                      {kindLabel(step.kind)}
                    </span>
                  </div>
                  <p>
                    {local({ en: "Reason", ja: "理由" })}: {step.reason}
                  </p>
                  <p className="text-muted-foreground">
                    {step.sources.length
                      ? step.sources.join(", ")
                      : step.selectHolder}{" "}
                    →{" "}
                    {step.destinations.length
                      ? step.destinations
                          .map((dest) => `${dest.holder}: ${dest.instruction}`)
                          .join(" | ")
                      : local({ en: "Retired", ja: "廃止" })}
                  </p>
                  {step.retireReason && (
                    <p className="text-destructive">
                      {local({ en: "Retire reason", ja: "廃止理由" })}:{" "}
                      {step.retireReason}
                    </p>
                  )}
                </li>
              ))}
            </ol>
          )}
        </div>
      )}
      {safeMigrations.length > 0 && (
        <div className="space-y-1.5">
          <p className="font-medium">
            {local({ en: "Migration history", ja: "移行履歴" })}
          </p>
          <div className="space-y-1.5">
            {safeMigrations.map((record) => (
              <MigrationCard
                key={record.id}
                record={record}
                onSelectPiece={(pieceId) =>
                  setPieceId(selected === pieceId ? "" : pieceId)
                }
              />
            ))}
          </div>
        </div>
      )}
    </section>
  );
}

export function MigrationEditorSection({
  workPieces,
  participants,
  migrations,
  baseMigrationMode,
  migrationMode,
  onChangeMode,
  draftMigration,
  onChangeDraft,
  approveMigration,
  onChangeApprove,
  validationErrors,
}: {
  workPieces: readonly WorkPiece[];
  participants: readonly Member[];
  migrations: readonly MigrationRecord[];
  baseMigrationMode?: MigrationMode;
  migrationMode: MigrationMode | undefined;
  onChangeMode: (mode: MigrationMode | undefined) => void;
  draftMigration: MigrationPlan | null;
  onChangeDraft: (plan: MigrationPlan | null) => void;
  approveMigration: boolean;
  onChangeApprove: (approved: boolean) => void;
  validationErrors: readonly string[];
}) {
  const { t } = useI18n();
  const { local, modeLabel, statusLabel, kindLabel } = useMigrationLabels();
  const [selectedSources, setSelectedSources] = useState<string[]>([]);
  const safePieces = sanitizeWorkPieces(workPieces);
  const participantIds = participants.map((p) => p.id);
  const awaiting = migrationAwaitingApproval(
    migrations,
    migrationMode ?? baseMigrationMode,
  );
  const effectiveMode = migrationMode ?? baseMigrationMode ?? "automatic";

  const ensureDraft = (): MigrationPlan =>
    draftMigration ?? createDraftMigration();

  const updateMapping = (index: number, next: MigrationMapping) => {
    const draft = ensureDraft();
    onChangeDraft({
      ...draft,
      mappings: draft.mappings.map((m, i) => (i === index ? next : m)),
    });
  };

  const addMapping = (mapping: MigrationMapping) => {
    const draft = ensureDraft();
    onChangeDraft({
      ...draft,
      mappings: [...draft.mappings, mapping],
    });
  };

  const addFromSelected = (retire = false) => {
    const defaultHolder = participantIds[0] ?? "";
    addMapping({
      sources: [...selectedSources],
      destinations: retire
        ? []
        : [
            {
              holder: defaultHolder,
              instruction: "",
            },
          ],
      ...(retire ? { retire_reason: "" } : {}),
    });
    setSelectedSources([]);
  };

  return (
    <details
      className="space-y-2 rounded border p-2 text-xs"
      open={
        Boolean(draftMigration) ||
        Boolean(awaiting) ||
        approveMigration ||
        (migrationMode !== undefined && migrationMode !== baseMigrationMode)
      }
    >
      <summary className="cursor-pointer font-medium">
        {local({
          en: "Migration plan and mode",
          ja: "移行計画と移行モード",
        })}
      </summary>
      <div className="space-y-3 pt-2">
        <label className="block space-y-1">
          <span>{local({ en: "Migration mode", ja: "移行モード" })}</span>
          <select
            className={inputStyle}
            value={effectiveMode}
            onChange={(e) => onChangeMode(e.target.value as MigrationMode)}
          >
            {MIGRATION_MODES.map((mode) => (
              <option key={mode} value={mode}>
                {modeLabel(mode)}
              </option>
            ))}
          </select>
        </label>

        {awaiting && (
          <div className="space-y-1.5 rounded border border-primary/60 bg-accent/20 p-2">
            <p className="font-medium">
              {local({
                en: "Pending migration awaiting review",
                ja: "確認待ちの移行計画",
              })}{" "}
              · {statusLabel(awaiting.status)}
            </p>
            <MigrationCard record={awaiting} />
            <button
              type="button"
              className="rounded border px-2 py-0.5"
              onClick={() => onChangeDraft(createDraftMigration(awaiting))}
            >
              {local({
                en: "Load pending migration into editor",
                ja: "保留中の移行をエディタに読み込む",
              })}
            </button>
          </div>
        )}

        {safePieces.length > 0 && (
          <div className="space-y-1.5 rounded border p-2">
            <p className="font-medium">
              {local({
                en: "Live work pieces (select sources to map)",
                ja: "稼働中の作業片（移行元を選択）",
              })}
            </p>
            <div className="flex flex-wrap gap-2">
              {safePieces.map((piece) => {
                const checked = selectedSources.includes(piece.id);
                return (
                  <label
                    key={piece.id}
                    className="inline-flex items-center gap-1 rounded border px-1.5 py-0.5 font-mono"
                  >
                    <input
                      type="checkbox"
                      checked={checked}
                      onChange={(e) =>
                        setSelectedSources((current) =>
                          e.target.checked
                            ? [...current, piece.id]
                            : current.filter((id) => id !== piece.id),
                        )
                      }
                    />
                    {`${piece.id} (${piece.holder})`}
                  </label>
                );
              })}
            </div>
            <div className="flex flex-wrap gap-2">
              <button
                type="button"
                className="rounded border px-2 py-0.5"
                disabled={!selectedSources.length}
                onClick={() => addFromSelected(false)}
              >
                {local({
                  en: "Map selected pieces",
                  ja: "選択した作業片を割り当て",
                })}
              </button>
              <button
                type="button"
                className="rounded border px-2 py-0.5"
                disabled={!selectedSources.length}
                onClick={() => addFromSelected(true)}
              >
                {local({
                  en: "Retire selected pieces",
                  ja: "選択した作業片を廃止",
                })}
              </button>
            </div>
          </div>
        )}

        <div className="flex flex-wrap gap-2">
          <button
            type="button"
            className="rounded border px-2 py-0.5"
            onClick={() =>
              addMapping({
                sources: [],
                select_holder: participantIds[0] ?? "",
                destinations: [
                  { holder: participantIds[0] ?? "", instruction: "" },
                ],
              })
            }
          >
            {local({
              en: "Add holder-selected mapping",
              ja: "保持者指定マッピングを追加",
            })}
          </button>
          {draftMigration && (
            <button
              type="button"
              className="rounded border px-2 py-0.5 text-destructive"
              onClick={() => onChangeDraft(null)}
            >
              {local({
                en: "Clear migration plan",
                ja: "移行計画をクリア",
              })}
            </button>
          )}
        </div>

        {draftMigration && (
          <div className="space-y-2 rounded border p-2">
            <label className="block space-y-1">
              <span>{local({ en: "Migration reason", ja: "移行理由" })}</span>
              <input
                className={inputStyle}
                value={draftMigration.reason}
                placeholder={local({
                  en: "Explain why work is moving",
                  ja: "作業を移行する理由",
                })}
                onChange={(e) =>
                  onChangeDraft({ ...draftMigration, reason: e.target.value })
                }
              />
            </label>
            <label className="block space-y-1">
              <span>
                {local({ en: "Migration evidence", ja: "移行の根拠" })}
              </span>
              <input
                className={inputStyle}
                value={draftMigration.evidence}
                placeholder={local({
                  en: "Observations or request evidence",
                  ja: "観測事実や依頼の根拠",
                })}
                onChange={(e) =>
                  onChangeDraft({
                    ...draftMigration,
                    evidence: e.target.value,
                  })
                }
              />
            </label>

            {draftMigration.mappings.map((mapping, mappingIndex) => {
              const kind = mappingKind(mapping);
              const missingInLive = mapping.sources.filter(
                (src) => !safePieces.some((piece) => piece.id === src),
              );
              return (
                <fieldset
                  key={mappingIndex}
                  className="space-y-2 rounded border border-border p-2"
                >
                  <legend className="px-1 font-medium">
                    #{mappingIndex + 1} · {kindLabel(kind)}
                  </legend>
                  {safePieces.length > 0 && (
                    <div className="flex flex-wrap gap-2">
                      {safePieces.map((piece) => (
                        <label
                          key={piece.id}
                          className="inline-flex items-center gap-1 font-mono"
                        >
                          <input
                            type="checkbox"
                            checked={mapping.sources.includes(piece.id)}
                            onChange={(e) => {
                              const nextSources = e.target.checked
                                ? [...mapping.sources, piece.id]
                                : mapping.sources.filter(
                                    (id) => id !== piece.id,
                                  );
                              updateMapping(mappingIndex, {
                                ...mapping,
                                sources: nextSources,
                                ...(nextSources.length > 0
                                  ? { select_holder: undefined }
                                  : {}),
                              });
                            }}
                          />
                          {`${piece.id} (${piece.holder})`}
                        </label>
                      ))}
                    </div>
                  )}
                  {missingInLive.length > 0 && (
                    <p className="text-destructive" role="alert">
                      {local({
                        en: "Stale source pieces not in live work_pieces",
                        ja: "最新の work_pieces に存在しない古いソース",
                      })}
                      : {missingInLive.join(", ")}
                    </p>
                  )}
                  {mapping.sources.length === 0 && (
                    <label className="block space-y-1">
                      <span>
                        {local({
                          en: "Select holder (when sources are empty)",
                          ja: "対象保持者（ソースが空の場合）",
                        })}
                      </span>
                      <input
                        className={inputStyle}
                        list={`holders-${mappingIndex}`}
                        value={mapping.select_holder ?? ""}
                        onChange={(e) =>
                          updateMapping(mappingIndex, {
                            ...mapping,
                            select_holder: e.target.value,
                          })
                        }
                      />
                      <datalist id={`holders-${mappingIndex}`}>
                        {participantIds.map((pid) => (
                          <option key={pid} value={pid} />
                        ))}
                      </datalist>
                    </label>
                  )}
                  <label className="block space-y-1">
                    <span>
                      {local({
                        en: "Source atomic units (comma-separated, optional)",
                        ja: "移行元の単位ID（カンマ区切り・任意）",
                      })}
                    </span>
                    <input
                      className={inputStyle}
                      value={formatUnits(mapping.units)}
                      onChange={(e) => {
                        const units = parseUnits(e.target.value);
                        updateMapping(mappingIndex, {
                          ...mapping,
                          units: units.length ? units : undefined,
                        });
                      }}
                    />
                  </label>
                  <div className="space-y-1.5">
                    <p className="font-medium">
                      {local({ en: "Destinations", ja: "移行先" })}
                    </p>
                    {mapping.destinations.map((dest, destIndex) => {
                      const holderChoices = Array.from(
                        new Set([
                          ...participantIds,
                          ...(dest.holder ? [dest.holder] : []),
                        ]),
                      );
                      return (
                        <div
                          key={destIndex}
                          className="grid gap-1.5 rounded border p-1.5 sm:grid-cols-3"
                        >
                          <label className="space-y-0.5">
                            <span>{local({ en: "Holder", ja: "担当" })}</span>
                            <select
                              className={inputStyle}
                              value={dest.holder}
                              onChange={(e) => {
                                const nextDests: MigrationDestination[] =
                                  mapping.destinations.map((d, j) =>
                                    j === destIndex
                                      ? { ...d, holder: e.target.value }
                                      : d,
                                  );
                                updateMapping(mappingIndex, {
                                  ...mapping,
                                  destinations: nextDests,
                                });
                              }}
                            >
                              <option value="">—</option>
                              {holderChoices.map((pid) => (
                                <option key={pid} value={pid}>
                                  {pid}
                                </option>
                              ))}
                            </select>
                          </label>
                          <label className="space-y-0.5">
                            <span>
                              {local({ en: "Instruction", ja: "指示" })}
                            </span>
                            <input
                              className={inputStyle}
                              value={dest.instruction}
                              onChange={(e) => {
                                const nextDests = mapping.destinations.map(
                                  (d, j) =>
                                    j === destIndex
                                      ? { ...d, instruction: e.target.value }
                                      : d,
                                );
                                updateMapping(mappingIndex, {
                                  ...mapping,
                                  destinations: nextDests,
                                });
                              }}
                            />
                          </label>
                          <div className="space-y-0.5">
                            <label className="block space-y-0.5">
                              <span>{local({ en: "Units", ja: "単位" })}</span>
                              <input
                                className={inputStyle}
                                value={formatUnits(dest.units)}
                                onChange={(e) => {
                                  const units = parseUnits(e.target.value);
                                  const nextDests = mapping.destinations.map(
                                    (d, j) =>
                                      j === destIndex
                                        ? {
                                            ...d,
                                            units: units.length
                                              ? units
                                              : undefined,
                                          }
                                        : d,
                                  );
                                  updateMapping(mappingIndex, {
                                    ...mapping,
                                    destinations: nextDests,
                                  });
                                }}
                              />
                            </label>
                            <button
                              type="button"
                              className="underline"
                              onClick={() =>
                                updateMapping(mappingIndex, {
                                  ...mapping,
                                  destinations: mapping.destinations.filter(
                                    (_, j) => j !== destIndex,
                                  ),
                                })
                              }
                            >
                              {t("remove")}
                            </button>
                          </div>
                        </div>
                      );
                    })}
                    <button
                      type="button"
                      className="rounded border px-2 py-0.5"
                      onClick={() =>
                        updateMapping(mappingIndex, {
                          ...mapping,
                          destinations: [
                            ...mapping.destinations,
                            {
                              holder: participantIds[0] ?? "",
                              instruction: "",
                            },
                          ],
                        })
                      }
                    >
                      {t("add")} · {local({ en: "Destination", ja: "移行先" })}
                    </button>
                  </div>
                  {mapping.destinations.length > 1 && (
                    <label className="block space-y-1">
                      <span>
                        {local({
                          en: "Overlap reason (when units overlap)",
                          ja: "重複理由（単位が重複する場合）",
                        })}
                      </span>
                      <input
                        className={inputStyle}
                        value={mapping.overlap_reason ?? ""}
                        onChange={(e) =>
                          updateMapping(mappingIndex, {
                            ...mapping,
                            overlap_reason: e.target.value || undefined,
                          })
                        }
                      />
                    </label>
                  )}
                  {mapping.destinations.length === 0 && (
                    <label className="block space-y-1">
                      <span>
                        {local({
                          en: "Retire reason",
                          ja: "廃止理由",
                        })}
                      </span>
                      <input
                        className={inputStyle}
                        value={mapping.retire_reason ?? ""}
                        onChange={(e) =>
                          updateMapping(mappingIndex, {
                            ...mapping,
                            retire_reason: e.target.value || undefined,
                          })
                        }
                      />
                    </label>
                  )}
                  <button
                    type="button"
                    className="text-destructive underline"
                    onClick={() =>
                      onChangeDraft({
                        ...draftMigration,
                        mappings: draftMigration.mappings.filter(
                          (_, j) => j !== mappingIndex,
                        ),
                      })
                    }
                  >
                    {t("remove")}
                  </button>
                </fieldset>
              );
            })}
          </div>
        )}

        <label className="flex items-center gap-2 font-medium">
          <input
            type="checkbox"
            checked={approveMigration}
            onChange={(e) => onChangeApprove(e.target.checked)}
          />
          <span>
            {local({
              en: "Confirm and approve this migration",
              ja: "この移行計画を人が確認して承認する",
            })}
          </span>
        </label>

        {validationErrors.length > 0 && (
          <ul
            aria-label={local({
              en: "Migration checks",
              ja: "移行チェック",
            })}
            className="space-y-0.5 text-destructive"
          >
            {validationErrors.map((err, index) => (
              <li key={index}>{err}</li>
            ))}
          </ul>
        )}
      </div>
    </details>
  );
}
