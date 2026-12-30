import { DocumentField } from "./saved";
import { useRef, useState } from "react";
import { ApiError } from "../transport";
import { useI18n } from "../ui";
import { editableDocument, emptyDocument } from "./edit-model";
import {
  readTopology,
  sendRequest,
  queueBreaker,
  setQueueLimit,
  type BreakerHold,
  type MigrationMode,
  type MigrationPlan,
  type QueueLimit,
  type Snapshot,
} from "./api";
import {
  buildEditProposal,
  reconcileConcurrentUpdate,
  sanitizeMigrationRecord,
  sanitizeWorkPieces,
  validateMigrationDraft,
} from "./migration";
import { MigrationEditorSection } from "./migration-panel";
const pretty = (v: unknown) => JSON.stringify(v, null, 2);
export function ThreadEditor({
  id,
  snapshot,
  done,
}: {
  id: string;
  snapshot: Snapshot;
  done: () => void;
}) {
  const { t, local } = useI18n();
  const [base, setBase] = useState(snapshot.topology);
  const [baseWorkPieces, setBaseWorkPieces] = useState(() =>
    sanitizeWorkPieces(snapshot.work_pieces),
  );
  const [baseMigrationMode, setBaseMigrationMode] = useState<
    MigrationMode | undefined
  >(snapshot.migration_mode);
  const [baseMigrations, setBaseMigrations] = useState(() =>
    (snapshot.migrations ?? []).map(sanitizeMigrationRecord),
  );
  const [text, setText] = useState(() =>
    pretty(base?.document ?? emptyDocument),
  );
  const [migrationMode, setMigrationMode] = useState<MigrationMode | undefined>(
    snapshot.migration_mode,
  );
  const [draftMigration, setDraftMigration] = useState<MigrationPlan | null>(
    null,
  );
  const [approveMigration, setApproveMigration] = useState(false);
  const [reason, setReason] = useState(""),
    [notice, setNotice] = useState(""),
    [busy, setBusy] = useState(false),
    [limits, setLimits] = useState<QueueLimit[]>(snapshot.queue_limits ?? []),
    [revisions, setRevisions] = useState(
      snapshot.cleared_queue_revisions ?? {},
    ),
    [holds, setHolds] = useState<Record<string, BreakerHold>>(() =>
      Object.fromEntries(
        (snapshot.work_queues ?? []).flatMap((q) =>
          q.breaker_hold ? [[q.queue, q.breaker_hold]] : [],
        ),
      ),
    );
  const [lastWorkQueues, setLastWorkQueues] = useState(snapshot.work_queues);
  // Retain the mutation response while the polled queues are unchanged, but
  // reconcile holds before rendering whenever a new queue snapshot arrives.
  if (lastWorkQueues !== snapshot.work_queues) {
    setLastWorkQueues(snapshot.work_queues);
    setHolds(
      Object.fromEntries(
        (snapshot.work_queues ?? []).flatMap((q) =>
          q.breaker_hold ? [[q.queue, q.breaker_hold]] : [],
        ),
      ),
    );
  }
  const parsedDoc = editableDocument(text) ?? base?.document ?? emptyDocument;
  const migrationErrors = draftMigration
    ? validateMigrationDraft(draftMigration, baseWorkPieces, parsedDoc)
    : [];
  // The queue limit is a person's control outside the document: saving it
  // never writes a Topology Request (ADR 0193).
  const saveLimit = (
    queue: string,
    limit: { max_concurrency: number; why_limit: string } | null,
    expected_revision: number,
  ) => {
    void (async () => {
      try {
        const applied = await setQueueLimit(
          id,
          queue,
          limit ? { expected_revision, ...limit } : { expected_revision },
        );
        setRevisions((current) => ({ ...current, [queue]: applied.revision }));
        setLimits((current) => [
          ...current.filter((entry) => entry.queue !== queue),
          ...(applied.limit ? [applied.limit] : []),
        ]);
        setNotice(t("topLimitSaved"));
      } catch (e) {
        setNotice(e instanceof Error ? e.message : String(e));
      }
    })();
  };

  // Resuming or closing a Breaker Hold acts on the running queue, not on the
  // document, so it applies at once (#1849).
  const breaker = (queue: string, action: "resume" | "close") => {
    void (async () => {
      try {
        const summary = await queueBreaker(id, queue, action);
        setHolds((current) => {
          const rest = Object.fromEntries(
            Object.entries(current).filter(([name]) => name !== queue),
          );
          return summary.breaker_hold
            ? { ...rest, [queue]: summary.breaker_hold }
            : rest;
        });
        setNotice(
          t(action === "resume" ? "wqBreakerResumed" : "wqBreakerClosed"),
        );
      } catch (e) {
        setNotice(e instanceof Error ? e.message : String(e));
      }
    })();
  };

  const attempt = useRef<{ signature: string; key: string }>(undefined);
  const updateText = (next: string) => {
    setText(next);
    if (approveMigration) setApproveMigration(false);
  };
  const updateMode = (next: MigrationMode | undefined) => {
    setMigrationMode(next);
    if (approveMigration) setApproveMigration(false);
  };
  const updateDraft = (next: MigrationPlan | null) => {
    setDraftMigration(next);
    if (approveMigration) setApproveMigration(false);
  };
  async function send() {
    if (busy || !reason.trim()) return;
    setBusy(true);
    setNotice("");
    try {
      const edited = JSON.parse(text);
      async function review() {
        const latest = await readTopology(id);
        if (!latest.can_write) throw new Error(t("topReadOnly"));
        const reconciled = reconcileConcurrentUpdate({
          base,
          baseWorkPieces,
          baseMigrationMode,
          baseMigrations,
          editedDoc: edited,
          draftMigration,
          latest,
        });
        if (!reconciled.changed) return false;
        const revisionChanged =
          (latest.topology?.revision ?? 0) !== (base?.revision ?? 0);
        setText(pretty(reconciled.nextDoc));
        setBase(reconciled.nextBase);
        setBaseWorkPieces(reconciled.nextWorkPieces);
        setBaseMigrationMode(reconciled.nextMigrationMode);
        setMigrationMode(reconciled.nextMigrationMode);
        setBaseMigrations(reconciled.nextMigrations);
        if (reconciled.resetApproval) setApproveMigration(false);
        const parts: string[] = [
          revisionChanged
            ? t("topReapplied")
            : local({
                en: "Work pieces or migration state changed. Review before sending.",
                ja: "作業片または移行状態が更新されました。確認してから送信してください。",
              }),
        ];
        if (reconciled.staleReport.missingSources.length > 0) {
          parts.push(
            local({
              en: "Missing work pieces",
              ja: "存在しない作業片",
            }) +
              ": " +
              reconciled.staleReport.missingSources.join(", "),
          );
        }
        if (reconciled.staleReport.reassignedSources.length > 0) {
          parts.push(
            local({
              en: "Reassigned work pieces",
              ja: "担当が変わった作業片",
            }) +
              ": " +
              reconciled.staleReport.reassignedSources
                .map((item) => `${item.id} (${item.from} → ${item.to})`)
                .join(", "),
          );
        }
        setNotice(parts.join(" "));
        return true;
      }
      if (await review()) return;
      const proposal = buildEditProposal({
        baseRevision: base?.revision ?? 0,
        baseDoc: base?.document ?? emptyDocument,
        editedDoc: edited,
        reason,
        baseMigrationMode,
        nextMigrationMode: migrationMode,
        draftMigration,
        approveMigration,
        workPieces: baseWorkPieces,
        summaryFormatter: (c) => {
          const action =
            c.after === undefined
              ? "topRemoved"
              : c.before === undefined
                ? "topAdded"
                : "topChanged";
          return (
            t(action) + " " + c.path.split("/").filter(Boolean).join(" › ")
          );
        },
      });
      if (!proposal.ok) {
        setNotice(
          proposal.code === "no_changes"
            ? t("topNoChanges")
            : proposal.errors.join(" "),
        );
        return;
      }
      try {
        const request = proposal.request;
        const signature = JSON.stringify(request);
        if (attempt.current?.signature !== signature)
          attempt.current = { signature, key: crypto.randomUUID() };
        await sendRequest(id, request, attempt.current.key);
      } catch (e) {
        if (e instanceof ApiError && e.status === 409 && (await review()))
          return;
        throw e;
      }
      done();
    } catch (e) {
      setNotice(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }
  return (
    <section className="space-y-2">
      <DocumentField
        text={text}
        change={updateText}
        limit={{ limits, revisions, save: saveLimit, holds, breaker }}
        maxRounds={snapshot.rounds_cap}
      />
      <MigrationEditorSection
        workPieces={baseWorkPieces}
        participants={parsedDoc.participants}
        migrations={baseMigrations}
        baseMigrationMode={baseMigrationMode}
        migrationMode={migrationMode}
        onChangeMode={updateMode}
        draftMigration={draftMigration}
        onChangeDraft={updateDraft}
        approveMigration={approveMigration}
        onChangeApprove={setApproveMigration}
        validationErrors={migrationErrors}
      />
      <label className="block">
        {t("topReason")}
        <textarea
          required
          className="w-full rounded border p-2"
          value={reason}
          onChange={(e) => setReason(e.target.value)}
        />
      </label>
      {notice && <p role="alert">{notice}</p>}
      <button
        className="rounded border px-2"
        disabled={busy || !reason.trim()}
        onClick={() => void send()}
      >
        {t("topSend")}
      </button>
      <button className="ml-2" onClick={done} disabled={busy}>
        {t("cancel")}
      </button>
    </section>
  );
}
