import { useQuery } from "@tanstack/react-query";
import { useState } from "react";
import { readDefault, writeDefault } from "./api";
import { useI18n, Field } from "../ui";
import { Input } from "../components/ui/input";
import { Button } from "../components/ui/button";
export function DefaultConductorModel({
  tenant,
  canUpdate,
}: {
  tenant: string;
  canUpdate: boolean;
}) {
  const { t } = useI18n();
  const q = useQuery({
    queryKey: ["conductor-model", tenant],
    queryFn: ({ signal }) => readDefault(tenant, signal),
    retry: false,
  });
  const [notice, setNotice] = useState(""),
    [busy, setBusy] = useState(false);
  if (q.isError) return <p role="alert">{q.error.message}</p>;
  if (!q.data) return null;
  const selected = q.data.task_model;
  return (
    <form
      id="conductor-model"
      key={JSON.stringify(selected)}
      className="grid gap-2 border-t pt-3"
      onSubmit={async (e) => {
        e.preventDefault();
        if (!canUpdate || busy) return;
        const fd = new FormData(e.currentTarget),
          id = String(fd.get("id")).trim(),
          version = String(fd.get("version")).trim();
        if (!id && version) {
          setNotice(t("topBoth"));
          return;
        }
        setBusy(true);
        try {
          await writeDefault(
            tenant,
            id
              ? {
                  model: version ? { id, version } : { id },
                  reasoning_effort:
                    selected?.model.id === id &&
                    (selected.model.version ?? "latest") ===
                      (version || "latest")
                      ? selected.reasoning_effort
                      : null,
                }
              : null,
          );
          await q.refetch();
          setNotice(t("saved"));
        } catch (err) {
          setNotice(String(err));
        } finally {
          setBusy(false);
        }
      }}
    >
      <h3>{t("topDefaultModel")}</h3>
      <Field label={t("topModelId")}>
        <Input
          name="id"
          defaultValue={selected?.model.id ?? ""}
          readOnly={!canUpdate}
        />
      </Field>
      <Field label={t("topModelVersion")}>
        <Input
          name="version"
          defaultValue={
            selected?.model.version === "latest"
              ? ""
              : (selected?.model.version ?? "")
          }
          placeholder="latest"
          readOnly={!canUpdate}
        />
      </Field>
      {canUpdate && <Button disabled={busy}>{t("save")}</Button>}
      {notice && <p role="status">{notice}</p>}
    </form>
  );
}
