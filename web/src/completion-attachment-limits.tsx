import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { CapacityLimitsList, CapacityLimitsRow } from "./generated/models";
import { apiFetch } from "./transport";
import { Hint } from "./components/patterns";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { Field, Panel, useI18n } from "./ui";

const queryKey = ["capacity-limits"] as const;

export function CompletionAttachmentLimits({ tenant }: { tenant?: string }) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const query = useQuery({
    queryKey,
    queryFn: () => apiFetch<CapacityLimitsList>("/api/capacity-limits"),
  });
  const data = query.data;
  // A dashboard fixture or an older server can answer with a different shape.
  // Treat that as unavailable instead of reading fields it does not have.
  const list =
    data &&
    !Array.isArray(data) &&
    data.deployment &&
    Array.isArray(data.tenants)
      ? data
      : undefined;
  const row = tenant
    ? list?.tenants.find((item) => item.tenant === tenant)
    : list?.deployment;
  const files =
    (tenant ? list?.deployment.completion_attachment_files : undefined) ??
    list?.file_completion_attachment_files;
  const bytes =
    (tenant ? list?.deployment.completion_attachment_bytes : undefined) ??
    list?.file_completion_attachment_bytes;
  return (
    <Panel
      title={ja ? "完了メッセージの添付上限" : "Completion attachment limits"}
    >
      {(query.isError || (data !== undefined && !list)) && (
        <p role="alert">
          {ja
            ? "添付上限を読み込めません。"
            : "Unable to load attachment limits."}
        </p>
      )}
      {list && (
        <LimitsForm
          key={`${tenant ?? "deployment"}:${row?.revision ?? 0}`}
          tenant={tenant}
          row={row}
          files={files}
          bytes={bytes}
        />
      )}
    </Panel>
  );
}

function LimitsForm({
  tenant,
  row,
  files,
  bytes,
}: {
  tenant?: string;
  row?: CapacityLimitsRow;
  files?: number;
  bytes?: number;
}) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const client = useQueryClient();
  const [invalid, setInvalid] = useState(false);
  const save = useMutation({
    mutationFn: (limits: { files: number | null; bytes: number | null }) =>
      apiFetch<CapacityLimitsRow>(
        tenant
          ? `/api/capacity-limits/tenants/${encodeURIComponent(tenant)}`
          : "/api/capacity-limits/deployment",
        {
          method: "PUT",
          body: JSON.stringify({
            retained_bytes: row?.retained_bytes ?? null,
            scratch_capacity_bytes: row?.scratch_capacity_bytes ?? null,
            completion_attachment_files: limits.files,
            completion_attachment_bytes: limits.bytes,
            expected_revision: row?.revision ?? 0,
          }),
        },
      ),
    onSettled: () => client.invalidateQueries({ queryKey }),
  });
  return (
    <form
      className="grid gap-3"
      onSubmit={(event) => {
        event.preventDefault();
        const form = new FormData(event.currentTarget);
        const count = Number(form.get("files"));
        const size = Number(form.get("bytes"));
        const valid = [count, size].every(Number.isSafeInteger);
        setInvalid(!valid);
        if (valid) {
          save.mutate({
            files: form.get("files") === "" ? null : count,
            bytes: form.get("bytes") === "" ? null : size,
          });
        }
      }}
    >
      <Hint>
        {tenant
          ? ja
            ? "空欄の項目には Deployment の上限が適用されます。"
            : "Blank fields inherit the Deployment limits."
          : ja
            ? "空欄の項目には Deployment の設定ファイルの値が適用されます。"
            : "Blank fields use the Deployment configuration defaults."}
      </Hint>
      <div className="grid gap-3 sm:grid-cols-2">
        <Field label={ja ? "ファイル数" : "Maximum files"}>
          <Input
            name="files"
            type="number"
            min={0}
            step={1}
            placeholder={files?.toString()}
            defaultValue={row?.completion_attachment_files ?? ""}
          />
        </Field>
        <Field label={ja ? "合計バイト数" : "Maximum total bytes"}>
          <Input
            name="bytes"
            type="number"
            min={0}
            step={1}
            placeholder={bytes?.toString()}
            defaultValue={row?.completion_attachment_bytes ?? ""}
          />
        </Field>
      </div>
      {invalid && (
        <p role="alert">
          {ja
            ? "正確に表現できる整数を入力してください。"
            : "Enter an integer this browser can represent exactly."}
        </p>
      )}
      {save.isError && <p role="alert">{save.error.message}</p>}
      <div>
        <Button type="submit" disabled={save.isPending}>
          {ja ? "保存" : "Save limits"}
        </Button>
      </div>
    </form>
  );
}
