import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../api/client";
import { Loaded, onSubmit, FormFooter } from "../components/form";
import { formClass, Hint } from "../components/patterns";
import { JsonField } from "../components/json-field";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { useCopy, localized, Modal, Field } from "../ui";
import { useWorkspace } from "../workspaces/context";

const text = localized(
  {
    title: "Search terms and event chains",
    equivalents: "Equivalent terms",
    rejected: "Do not learn again",
    limit: "Maximum event hops",
    hint: 'Use pairs such as [["請求書", "invoice"]]. Manual pairs remain available when Dreaming is off.',
    save: "Save settings",
  },
  {
    title: "検索語とイベント連鎖",
    equivalents: "同義語",
    rejected: "再学習しない組み合わせ",
    limit: "イベント転送の上限",
    hint: '[["請求書", "invoice"]] のように指定します。手動で登録した同義語は Dreaming がオフでも有効です。',
    save: "設定を保存",
  },
);
export const SearchPolicy = () => {
  const { administers } = useWorkspace();
  const copy = useCopy(text);
  const [open, setOpen] = useState(false);
  if (!administers) return null;
  return (
    <>
      <Button size="sm" variant="outline" onClick={() => setOpen(true)}>
        {copy.title}
      </Button>
      {open && (
        <Modal title={copy.title} close={() => setOpen(false)}>
          <Editor close={() => setOpen(false)} />
        </Modal>
      )}
    </>
  );
};
const Editor = ({ close }: { close: () => void }) => {
  const ws = useWorkspace().workspace.id;
  const copy = useCopy(text);
  const client = useQueryClient();
  const queryKey = ["memory-policy", ws];
  const load = useQuery({
    queryKey,
    queryFn: ({ signal }) => api.memory.policy(ws, { signal }),
  });
  const [pairs, setPairs] = useState<string>();
  const [blocked, setBlocked] = useState<string>();
  const save = useMutation({
    mutationFn: (form: FormData) =>
      api.memory.updatePolicy(ws, {
        max_hops: Number(form.get("limit")),
        equivalents:
          pairs === undefined ? load.data?.equivalents : JSON.parse(pairs),
        rejected:
          blocked === undefined ? load.data?.rejected : JSON.parse(blocked),
      }),
    onSuccess: async () => {
      close();
      await client.invalidateQueries({ queryKey });
    },
  });
  return (
    <Loaded query={load}>
      {(policy) => (
        <form
          className={formClass}
          onSubmit={onSubmit((form) => save.mutate(form))}
        >
          <Field label={copy.limit}>
            <Input
              type="number"
              name="limit"
              required
              min={1}
              max={32}
              defaultValue={policy.max_hops}
            />
          </Field>
          <Hint>{copy.hint}</Hint>
          <JsonField
            label={copy.equivalents}
            value={pairs ?? JSON.stringify(policy.equivalents)}
            onChange={setPairs}
            rows={4}
          />
          <JsonField
            label={copy.rejected}
            value={blocked ?? JSON.stringify(policy.rejected)}
            onChange={setBlocked}
            rows={4}
          />
          <FormFooter
            pending={save.isPending}
            error={save.error}
            label={copy.save}
            cancel={close}
          />
        </form>
      )}
    </Loaded>
  );
};
