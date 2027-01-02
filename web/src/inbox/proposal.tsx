import { useState } from "react";
import { useQuery, useQueryClient, useMutation } from "@tanstack/react-query";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { NewTask } from "../api/types";
import { Loaded, FormFooter, onSubmit } from "../components/form";
import { JsonField } from "../components/json-field";
import { formClass, Hint } from "../components/patterns";
import { Input } from "../components/ui/input";
import { Textarea } from "../components/ui/textarea";
import { localized, useCopy, Field, Modal } from "../ui";

const text = localized(
  {
    title: "Task proposal",
    name: "Title",
    goal: "Goal",
    options: "Agents, limits, input files and case keys",
    accept: "Create Task",
    decline: "Decline proposal",
  },
  {
    title: "タスクの提案",
    name: "タイトル",
    goal: "ゴール",
    options: "担当、実行上限、入力ファイル、案件キー",
    accept: "タスクを作成",
    decline: "提案を却下",
  },
);
type Target = { ws: string; task: string; id: string; summary: string };
export const Proposal = ({ ws, task, id, summary }: Target) => {
  const copy = useCopy(text);
  const [open, setOpen] = useState(false);
  const query = useQuery({
    queryKey: ["proposal", ws, task, id],
    queryFn: ({ signal }) => api.inbox.proposal(ws, task, id, { signal }),
    enabled: open,
    gcTime: 0,
  });
  return (
    <>
      <button
        className="grid min-h-14 w-full gap-1 p-2 text-left hover:bg-accent"
        onClick={() => setOpen(true)}
      >
        {summary}
        <Hint>{copy.title}</Hint>
      </button>
      {open && (
        <Modal title={copy.title} close={() => setOpen(false)} wide>
          <Loaded query={query}>
            {({ start, reason }) => (
              <Review
                ws={ws}
                task={task}
                id={id}
                start={start}
                reason={reason}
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
  ws,
  task,
  id,
  start,
  reason,
  close,
}: Omit<Target, "summary"> & {
  start: NewTask;
  reason: string;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { title, request, ...settings } = start;
  const [options, setOptions] = useState(JSON.stringify(settings, null, 2));
  const decision = useMutation({
    mutationFn: (form: FormData | null) =>
      api.inbox.decide(
        ws,
        task,
        id,
        form
          ? {
              ...JSON.parse(options),
              title: form.get("title"),
              request: form.get("request"),
            }
          : { decline: true },
      ),
    onSuccess: async () => {
      close();
      await Promise.all([
        client.invalidateQueries(queries.inbox()),
        client.invalidateQueries(queries.tasks(ws)),
      ]);
    },
  });
  return (
    <form
      className={formClass}
      onSubmit={onSubmit((form) => decision.mutate(form))}
    >
      <Hint>{reason}</Hint>
      <Field label={copy.name}>
        <Input name="title" defaultValue={title} required maxLength={200} />
      </Field>
      <Field label={copy.goal}>
        <Textarea name="request" defaultValue={request} required rows={4} />
      </Field>
      <JsonField
        label={copy.options}
        value={options}
        onChange={setOptions}
        object
        rows={10}
      />
      <button
        type="button"
        disabled={decision.isPending}
        onClick={() => decision.mutate(null)}
      >
        {copy.decline}
      </button>
      <FormFooter
        label={copy.accept}
        pending={decision.isPending}
        error={decision.error}
        cancel={close}
      />
    </form>
  );
};
