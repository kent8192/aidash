import { useRef, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { Button } from "../components/ui/button";
import { Textarea } from "../components/ui/textarea";
import { taskCreate, threadCorrect, threadGet } from "../generated/aidash";
import { useI18n } from "../ui";

type DriveVersion = { drive_id: string; version: number; paths: string[] };

export function DeliverableCorrection({
  thread,
  completion,
  versions,
}: {
  thread: string;
  completion: string;
  versions: DriveVersion[];
}) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const client = useQueryClient();
  const [selected, setSelected] = useState(0);
  const [sending, setSending] = useState(false);
  const [created, setCreated] = useState<{ thread?: string } | null>(null);
  const [error, setError] = useState("");
  const previous = useRef<{ body: string; key: string } | null>(null);
  const version = versions[selected];
  if (!version) return null;

  return (
    <details className="mt-2 border-t border-border pt-2">
      <summary className="cursor-pointer font-medium">
        {ja ? "修正を依頼" : "Request a correction"}
      </summary>
      <form
        className="mt-2 grid gap-2"
        onSubmit={async (event) => {
          event.preventDefault();
          if (sending) return;
          const form = event.currentTarget;
          const values = new FormData(form);
          const paths = values.getAll("path").map(String);
          const description = String(values.get("correction") ?? "").trim();
          if (!description || paths.length === 0) {
            setError(
              ja
                ? "ファイルを選び、修正内容を入力してください。"
                : "Select a file and describe the correction.",
            );
            return;
          }
          const source = {
            completion_message_id: completion,
            drive_versions: [{ ...version, paths }],
          };
          setSending(true);
          setCreated(null);
          setError("");
          try {
            const { tasks } = await threadGet(thread);
            const root = tasks
              .filter((task) => task.parent_id == null)
              .sort((a, b) => a.created_at.localeCompare(b.created_at))
              .at(-1);
            if (root?.status === "COMPLETED") {
              // The Thread met its Goal and stays closed. A new one corrects it.
              const opened = await threadCorrect(thread, {
                ...source,
                reason: description,
              });
              setCreated({ thread: opened.id });
            } else {
              const input = {
                title: ja ? "成果物の修正" : "Correct deliverable",
                description,
                requirements: { corrects_deliverable: source },
                parent_id: root?.id ?? null,
              };
              const body = JSON.stringify(input);
              const key =
                previous.current?.body === body
                  ? previous.current.key
                  : crypto.randomUUID();
              previous.current = { body, key };
              await taskCreate(thread, input, {
                headers: { "Idempotency-Key": key },
              });
              setCreated({});
            }
            form.reset();
            setSelected(0);
            previous.current = null;
            await client.invalidateQueries({ queryKey: ["thread", thread] });
          } catch (reason) {
            setError(reason instanceof Error ? reason.message : String(reason));
          } finally {
            setSending(false);
          }
        }}
      >
        <label>
          <span className="mr-2">{ja ? "Drive の版" : "Drive version"}</span>
          <select
            className="max-w-full rounded border border-border bg-background p-1"
            value={selected}
            onChange={(event) => setSelected(Number(event.currentTarget.value))}
          >
            {versions.map((entry, index) => (
              <option key={`${entry.drive_id}:${entry.version}`} value={index}>
                {entry.version} · {entry.paths.join(", ")}
              </option>
            ))}
          </select>
        </label>
        <fieldset
          key={`${version.drive_id}:${version.version}`}
          className="grid gap-1"
        >
          <legend>{ja ? "対象ファイル" : "Files to correct"}</legend>
          {version.paths.map((path) => (
            <label key={path} className="flex gap-2 break-all">
              <input name="path" type="checkbox" value={path} defaultChecked />
              {path}
            </label>
          ))}
        </fieldset>
        <Textarea
          name="correction"
          aria-label={ja ? "修正内容" : "Correction instructions"}
          required
          placeholder={ja ? "変更する内容を入力" : "Describe what to change"}
        />
        <Button
          type="submit"
          size="sm"
          className="justify-self-start"
          disabled={sending}
        >
          {ja ? "修正 Task を作成" : "Create correction task"}
        </Button>
        {created && (
          <p role="status">
            {created.thread ? (
              <a
                className="underline"
                href={`/collaboration?channel=${encodeURIComponent(created.thread)}`}
              >
                {ja
                  ? "新しい Thread で修正を始めました。"
                  : "A new Thread corrects it."}
              </a>
            ) : ja ? (
              "修正 Task を作成しました。"
            ) : (
              "Correction task created."
            )}
          </p>
        )}
        {error && <p role="alert">{error}</p>}
      </form>
    </details>
  );
}
