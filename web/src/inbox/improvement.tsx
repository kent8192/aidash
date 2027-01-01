import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../api/client";
import type { InboxItem, Revision } from "../api/types";
import { queries } from "../api/queries";
import { Loaded, FormFooter, onSubmit } from "../components/form";
import { formClass, Hint, Notice } from "../components/patterns";
import { NativeSelect } from "../components/ui/native-select";
import { localized, useCopy, Field, Modal } from "../ui";
import { inboxCopy } from "./copy";

const text = localized(
  {
    before: "Current",
    after: "Proposed",
    share: "Share with Tenant",
    adopt: "Publish version",
    draft: "Create Duty draft",
    decline: "Decline",
    model: "Model for new Agent",
    notice:
      "Tenant administrators will see the target, replacement, rationale and benefit. Check these for private details before sharing.",
  },
  {
    before: "現在",
    after: "変更案",
    share: "テナントに共有",
    adopt: "新しい版を公開",
    draft: "定期タスクの下書きを作成",
    decline: "却下",
    model: "新しい担当のモデル",
    notice:
      "対象、変更案、理由、期待する効果がテナント管理者に共有されます。非公開の情報が含まれていないか確認してください。",
  },
);

export const Improvement = ({ item }: { item: InboxItem }) => {
  const [open, setOpen] = useState(false);
  const label = useCopy(inboxCopy).kinds[item.kind];
  const query = useQuery({
    queryKey: ["improvement", item.tenant_id, item.workspace_id, item.id],
    queryFn: ({ signal }) => api.inbox.revision(item, { signal }),
    enabled: open,
    gcTime: 0,
  });
  return (
    <>
      <button
        className="grid w-full gap-1 p-2 text-left hover:bg-accent"
        onClick={() => setOpen(true)}
      >
        {item.summary}
        <Hint>{label}</Hint>
      </button>
      {open && (
        <Modal title={label} close={() => setOpen(false)} wide>
          <Loaded query={query}>
            {(revision) => (
              <Review
                item={item}
                revision={revision}
                close={() => setOpen(false)}
              />
            )}
          </Loaded>
        </Modal>
      )}
    </>
  );
};
const Review = ({
  item,
  revision,
  close,
}: {
  item: InboxItem;
  revision: Revision;
  close: () => void;
}) => {
  const { change, before, version } = revision;
  const copy = useCopy(text);
  const client = useQueryClient();
  const publish = item.kind === "registry_proposal";
  const needModel = publish && change.kind === "new_agent";
  const models = useQuery({
    queryKey: ["proposal-models", item.tenant_id],
    queryFn: ({ signal }) => api.models.list(item.tenant_id, { signal }),
    enabled: needModel,
  });
  const decide = useMutation({
    mutationFn: (form: FormData | null) =>
      api.inbox.resolve(
        item,
        form
          ? {
              approve: revision,
              ...(needModel
                ? {
                    engine: {
                      kind: "internal_model",
                      model_id: form.get("model"),
                    },
                  }
                : {}),
            }
          : { decline: true },
      ),
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.inbox());
    },
  });
  const duty = change.kind === "duty";
  return (
    <form
      className={formClass}
      onSubmit={onSubmit((form) => decide.mutate(form))}
    >
      <strong>
        {change.kind} · {change.target} {version}
      </strong>
      {!publish && !duty && <Notice>{copy.notice}</Notice>}
      <p>{change.rationale}</p>
      <p>{change.benefit}</p>
      {before && (
        <div>
          <Hint>{copy.before}</Hint>
          <pre className="whitespace-pre-wrap break-words">{before}</pre>
        </div>
      )}
      <div>
        <Hint>{copy.after}</Hint>
        <pre className="whitespace-pre-wrap break-words">
          {change.replacement}
        </pre>
      </div>
      {needModel && (
        <Loaded query={models}>
          {(all) => (
            <Field label={copy.model}>
              <NativeSelect required name="model" defaultValue="">
                <option value="">–</option>
                {all.map((m) => (
                  <option key={m.id} value={m.id}>
                    {m.label}
                  </option>
                ))}
              </NativeSelect>
            </Field>
          )}
        </Loaded>
      )}
      <button
        type="button"
        disabled={decide.isPending}
        onClick={() => decide.mutate(null)}
      >
        {copy.decline}
      </button>
      <FormFooter
        label={publish ? copy.adopt : duty ? copy.draft : copy.share}
        disabled={needModel && !models.data?.length}
        pending={decide.isPending}
        error={decide.error}
        cancel={close}
      />
    </form>
  );
};
