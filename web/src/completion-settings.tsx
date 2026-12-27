import { useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Field, useI18n } from "./ui";
import { NativeSelect } from "./components/ui/native-select";
import { Button } from "./components/ui/button";
import { Alert } from "./components/patterns";
import { threadUpdate } from "./generated/aidash";
import type { Thread } from "./types";

export function ReviewOverride({
  value,
  change,
}: {
  value: boolean | null;
  change: (value: boolean | null) => void;
}) {
  const { t } = useI18n();
  return (
    <Field label={t("completionReview")}>
      <NativeSelect
        value={value == null ? "" : String(value)}
        onChange={({ target }) =>
          change(target.value === "" ? null : target.value === "true")
        }
      >
        <option value="">{t("reviewInherit")}</option>
        <option value="true">{t("reviewRequired")}</option>
        <option value="false">{t("reviewOff")}</option>
      </NativeSelect>
    </Field>
  );
}

export function ThreadReviewSetting({ thread }: { thread: Thread }) {
  const { t } = useI18n();
  const client = useQueryClient();
  const original = thread.completion_review ?? null;
  const [value, setValue] = useState(original);
  const update = useMutation({
    mutationFn: () =>
      threadUpdate(thread.id, {
        revision: thread.revision,
        title: thread.title,
        completion_review: value,
      }),
    onSuccess: () =>
      client.invalidateQueries({ queryKey: ["thread", thread.id] }),
  });
  return (
    <div className="grid gap-2">
      <ReviewOverride value={value} change={setValue} />
      <Button
        type="button"
        size="sm"
        className="justify-self-start"
        disabled={update.isPending || original === value}
        onClick={() => update.mutate()}
      >
        {t("save")}
      </Button>
      {update.isError && <Alert>{update.error.message}</Alert>}
    </div>
  );
}
