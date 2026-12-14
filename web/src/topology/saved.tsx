import { StructureFields } from "./fields";
import { useRef, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { useI18n } from "../ui";
import { saveDraft } from "./api";
import { checkDocument, editableDocument } from "./edit-model";
/** The live Thread's Topology document: the structure of one team. */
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
/** Save the Thread's team or committed Task Plan as a draft (#1498). */
export function SaveDraft({
  id,
  revision,
  fromPlan = false,
}: {
  id: string;
  revision: number;
  fromPlan?: boolean;
}) {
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
            const draft = {
              revision,
              name: String(data.get("name") ?? ""),
              description: String(data.get("description") ?? ""),
            };
            const signature = JSON.stringify([id, draft]);
            if (attempt.current?.signature !== signature)
              attempt.current = { signature, key: crypto.randomUUID() };
            const saved = await saveDraft(id, draft, attempt.current.key);
            if ("pending" in saved) {
              setNotice(t("topDraftPending"));
              return;
            }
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
        {fromPlan ? (
          <p className="text-sm text-muted-foreground">
            {t("topDraftPlanHelp")}
          </p>
        ) : (
          <label>
            {t("description")}
            <textarea
              required
              className="block w-full rounded border"
              name="description"
            />
          </label>
        )}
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
