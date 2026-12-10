import { useRef, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { Button } from "../components/ui/button";
import { Textarea } from "../components/ui/textarea";
import { taskCreate } from "../generated/aidash";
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
  const [created, setCreated] = useState(false);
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
          const input = {
            title: ja ? "成果物の修正" : "Correct deliverable",
            description,
            requirements: {
              corrects_deliverable: {
                completion_message_id: completion,
                drive_versions: [{ ...version, paths }],
              },
            },
            parent_id: null,
          };
          const body = JSON.stringify(input);
          const key =
            previous.current?.body === body
              ? previous.current.key
              : crypto.randomUUID();
          previous.current = { body, key };
          setSending(true);
          setCreated(false);
          setError("");
          try {
            await taskCreate(thread, input, {
              headers: { "Idempotency-Key": key },
            });
            form.reset();
            setSelected(0);
            setCreated(true);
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
            {ja ? "修正 Task を作成しました。" : "Correction task created."}
          </p>
        )}
        {error && <p role="alert">{error}</p>}
      </form>
    </details>
  );
}
