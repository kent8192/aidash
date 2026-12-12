import { DocumentField } from "./saved";
import { useRef, useState } from "react";
import { ApiError } from "../transport";
import { useI18n } from "../ui";
import { changesTo, emptyDocument, reapply } from "./edit-model";
import {
  readTopology,
  sendRequest,
  setQueueLimit,
  type QueueLimit,
  type Snapshot,
} from "./api";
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
  const { t } = useI18n();
  const [base, setBase] = useState(snapshot.topology);
  const [text, setText] = useState(() =>
    pretty(base?.document ?? emptyDocument),
  );
  const [reason, setReason] = useState(""),
    [notice, setNotice] = useState(""),
    [busy, setBusy] = useState(false),
    [limits, setLimits] = useState<QueueLimit[]>(snapshot.queue_limits ?? []);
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

  const attempt = useRef<{ signature: string; key: string }>(undefined);
  async function send() {
    if (busy || !reason.trim()) return;
    setBusy(true);
    setNotice("");
    try {
      const edited = JSON.parse(text);
      async function review() {
        const latest = await readTopology(id);
        if (!latest.can_write) throw new Error(t("topReadOnly"));
        if ((latest.topology?.revision ?? 0) === (base?.revision ?? 0))
          return false;
        setText(
          pretty(
            reapply(
              base?.document ?? emptyDocument,
              edited,
              latest.topology?.document ?? emptyDocument,
            ),
          ),
        );
        setBase(latest.topology);
        setNotice(t("topReapplied"));
        return true;
      }
      if (await review()) return;
      const changes = changesTo(base?.document ?? emptyDocument, edited);
      if (!changes.length) {
        setNotice(t("topNoChanges"));
        return;
      }
      try {
        const request = {
          expected_revision: base?.revision ?? 0,
          document: edited,
          reason: reason.trim(),
          summary: changes
            .map((c) => {
              const action =
                c.after === undefined
                  ? "topRemoved"
                  : c.before === undefined
                    ? "topAdded"
                    : "topChanged";
              return (
                t(action) + " " + c.path.split("/").filter(Boolean).join(" › ")
              );
            })
            .join("\n"),
          changes,
        };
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
        change={setText}
        limit={{ limits, save: saveLimit }}
        maxRounds={snapshot.rounds_cap}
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
