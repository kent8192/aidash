import { StructureFields } from "./fields";
import { useRef, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useI18n } from "../ui";
import type { Entry } from "../types";
import { useTenantActions } from "../tenant-administration";
import type { State } from "../types";
import { registryCreate, registryGet } from "../generated/aidash";
import { transportGeneration } from "../transport";
import { saveDraft } from "./api";
import type { Topology } from "./document";
import {
  checkDocument,
  emptyDocument,
  editableDocument,
  drawableDocument,
} from "./edit-model";
import { TopologyPicture } from "./picture";
export function DocumentField({
  text,
  change,
  limit,
  maxRounds,
}: {
  text: string;
  change: (v: string) => void;
  limit?: import("./fields").LimitEditor;
  maxRounds?: number;
}) {
  const { t } = useI18n();
  const issues = checkDocument(text, maxRounds);
  const doc = editableDocument(text);
  return (
    <>
      {doc && (
        <StructureFields
          doc={doc}
          change={(value) => change(JSON.stringify(value, null, 2))}
          limit={limit}
          maxRounds={maxRounds}
        />
      )}
      <label className="block">
        {t("topDocument")}
        <textarea
          name="config"
          rows={18}
          className="w-full rounded border p-2 font-mono text-xs"
          value={text}
          onChange={(e) => change(e.target.value)}
        />
      </label>
      <ul aria-label={t("topChecks")}>
        {issues.map((issue, i) => (
          <li key={i}>{issue}</li>
        ))}
      </ul>
    </>
  );
}
export function SavedFields() {
  const [text, setText] = useState(() =>
    JSON.stringify(emptyDocument, null, 2),
  );
  const doc = drawableDocument(text);
  return (
    <>
      <DocumentField text={text} change={setText} />
      {doc && <TopologyPicture doc={doc} />}
    </>
  );
}
export function SavedPreview({
  reference,
}: {
  reference: { id: string; version: string };
}) {
  const { t } = useI18n();
  const q = useQuery({
    queryKey: [
      "topology-definition",
      transportGeneration(),
      reference.id,
      reference.version,
    ],
    queryFn: ({ signal }) =>
      registryGet(
        encodeURIComponent(reference.id),
        encodeURIComponent(reference.version),
        { signal },
      ),
    retry: false,
    gcTime: 0,
  });
  if (q.isError) return <p role="alert">{q.error.message}</p>;
  if (!q.data) return <p role="status">{t("loading")}</p>;
  return String(q.data.kind) === "topology" ? (
    <TopologyPicture doc={q.data.config as unknown as Topology} />
  ) : null;
}
export function SaveDraft({ id, revision }: { id: string; revision: number }) {
  const { t } = useI18n(),
    client = useQueryClient();
  const [busy, setBusy] = useState(false),
    [notice, setNotice] = useState("");
  const attempt = useRef<{ signature: string; key: string }>(undefined);
  return (
    <details>
      <summary>{t("topSaveDraft")}</summary>
      <form
        className="grid gap-2"
        onSubmit={async (e) => {
          e.preventDefault();
          if (busy) return;
          const data = new FormData(e.currentTarget);
          setBusy(true);
          setNotice("");
          try {
            const signature = JSON.stringify([
              id,
              revision,
              data.get("name"),
              data.get("description"),
            ]);
            if (attempt.current?.signature !== signature)
              attempt.current = { signature, key: crypto.randomUUID() };
            const saved = await saveDraft(
              id,
              revision,
              String(data.get("name")),
              String(data.get("description")),
              attempt.current.key,
            );
            setNotice(t("saved") + " · " + saved.id + "@" + saved.version);
            void client.invalidateQueries({ queryKey: ["registry-versions"] });
          } catch (err) {
            setNotice(String(err));
          } finally {
            setBusy(false);
          }
        }}
      >
        <label>
          {t("name")}
          <input required className="ml-2 rounded border" name="name" />
        </label>
        <label>
          {t("description")}
          <textarea
            required
            className="block w-full rounded border"
            name="description"
          />
        </label>
        <button
          className="justify-self-start rounded border px-2"
          disabled={busy}
        >
          {t("topSaveDraft")}
        </button>
        {notice && <p role="status">{notice}</p>}
      </form>
    </details>
  );
}

export function SavedVersionEditor({
  entry,
  access,
}: {
  entry: Entry;
  access: State["access"];
}) {
  const { t } = useI18n(),
    { can } = useTenantActions(access),
    client = useQueryClient();
  const [text, change] = useState(() => JSON.stringify(entry.config, null, 2)),
    [version, setVersion] = useState(""),
    [notice, setNotice] = useState(""),
    [busy, setBusy] = useState(false);
  const attempt = useRef<{ signature: string; key: string }>(undefined);
  if (!can("registry.create")) return null;
  return (
    <details>
      <summary>{t("topEdit")}</summary>
      <form
        className="grid gap-2"
        onSubmit={async (e) => {
          e.preventDefault();
          if (busy || !version.trim() || version === entry.version) return;
          setBusy(true);
          try {
            const {
              id,
              kind,
              name,
              description,
              capabilities,
              tags,
              languages,
              schema,
            } = entry;
            const body = {
              id,
              kind,
              name,
              description,
              capabilities,
              tags,
              languages,
              schema,
              version: version.trim(),
              config: JSON.parse(text),
            };
            const signature = JSON.stringify(body);
            if (attempt.current?.signature !== signature)
              attempt.current = { signature, key: crypto.randomUUID() };
            await registryCreate(body, {
              headers: { "Idempotency-Key": attempt.current.key },
            });
            await client.invalidateQueries({ queryKey: ["registry-versions"] });
            setNotice(t("saved") + " · " + id + "@" + version);
          } catch (err) {
            setNotice(String(err));
          } finally {
            setBusy(false);
          }
        }}
      >
        <DocumentField text={text} change={change} />
        <label>
          {t("version")}
          <input
            className="ml-2 border"
            required
            value={version}
            onChange={(e) => setVersion(e.target.value)}
          />
        </label>
        <button
          className="justify-self-start rounded border px-2"
          disabled={busy || !version || version === entry.version}
        >
          {t("topSaveVersion")}
        </button>
        {notice && <p role="status">{notice}</p>}
      </form>
    </details>
  );
}
