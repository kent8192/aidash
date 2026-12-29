import {
  keepPreviousData,
  useMutation,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { Brain, Pencil, Plus, Trash2 } from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import { queries, workspaceKey } from "../api/queries";
import type { MemoryNote } from "../api/types";
import { ConfirmDialog, Loaded } from "../components/form";
import {
  EmptyState,
  Hint,
  MainColumn,
  RowList,
  ScreenHeader,
} from "../components/patterns";
import { SearchInput } from "../components/search-input";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useDebounced } from "../use-debounced";
import { useWorkspace } from "../workspaces/context";
import type { ShownNote } from "./model";
import { NoteDialog } from "./note-dialog";

const text = localized<{
  title: string;
  about: string;
  dreamingOn: string;
  dreamingOff: string;
  add: string;
  search: string;
  none: string;
  more: string;
  empty: string;
  emptyBody: string;
  by: Record<MemoryNote["updated_by_kind"], string>;
  task: string;
  edit: (title: string) => string;
  remove: (title: string) => string;
  removeAction: string;
  removeBody: string;
}>(
  {
    title: "Memory",
    about:
      "Notes are suggestions that Agents look up when they need them. Nothing is handed to an Agent at the start of its work, no note counts as proven, and it makes no difference who wrote it.",
    dreamingOn: "Dreaming is on: it adds and tidies notes after Tasks.",
    dreamingOff: "Dreaming is off: only people and Agents write notes.",
    add: "New note",
    search: "Search notes",
    none: "No note matches.",
    more: "More notes match. Add a word to narrow the search.",
    empty: "No notes yet",
    emptyBody:
      "Write down what the next Task should not have to find out again.",
    by: {
      person: "Changed by a person",
      agent: "Changed by an Agent",
      dreaming: "Changed by Dreaming",
    },
    task: "Source Task",
    edit: (title) => `Edit: ${title}`,
    remove: (title) => `Delete: ${title}`,
    removeAction: "Delete note",
    removeBody: "Agents can no longer find this note. This cannot be undone.",
  },
  {
    title: "メモリー",
    about:
      "ノートは、エージェントが必要なときに検索して読む提案です。作業の開始時に自動で渡されることはなく、正しいと保証されたノートもありません。誰が書いたかで扱いは変わりません。",
    dreamingOn: "Dreaming はオンです。タスクのあとにノートを追加・整理します。",
    dreamingOff:
      "Dreaming はオフです。ノートを書くのは人とエージェントだけです。",
    add: "新しいノート",
    search: "ノートを検索",
    none: "一致するノートがありません。",
    more: "ほかにも一致するノートがあります。語を足すと絞り込めます。",
    empty: "ノートはまだありません",
    emptyBody:
      "次のタスクで調べ直さずに済むように、分かったことを書き残せます。",
    by: {
      person: "人が更新",
      agent: "エージェントが更新",
      dreaming: "Dreaming が更新",
    },
    task: "元のタスク",
    edit: (title) => `編集: ${title}`,
    remove: (title) => `削除: ${title}`,
    removeAction: "ノートを削除",
    removeBody:
      "エージェントはこのノートを見つけられなくなります。元に戻せません。",
  },
);

export function MemoryPage() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const [typed, setTyped] = useState("");
  const query = useDebounced(typed.trim());
  const notes = useQuery({
    ...queries.notes(workspace.id, query),
    placeholderData: keepPreviousData,
  });
  const [editing, setEditing] = useState<ShownNote | "new">();
  const [removing, setRemoving] = useState<ShownNote>();
  const add = (
    <Button type="button" size="sm" onClick={() => setEditing("new")}>
      <Plus aria-hidden />
      {copy.add}
    </Button>
  );
  return (
    <>
      <ScreenHeader title={copy.title} actions={add} />
      <MainColumn>
        <div className="grid gap-3">
          <Hint>{copy.about}</Hint>
          <Hint>
            <Link
              to="/w/$ws/settings"
              params={{ ws: workspace.id }}
              className="underline underline-offset-2"
            >
              {workspace.dreaming_enabled ? copy.dreamingOn : copy.dreamingOff}
            </Link>
          </Hint>
        </div>
        <div className="grid min-w-0 gap-3">
          <SearchInput
            label={copy.search}
            value={typed}
            onChange={(event) => setTyped(event.target.value)}
          />
          <Loaded query={notes}>
            {({ notes: found, has_more }) =>
              found.length === 0 ? (
                query ? (
                  <p
                    role="status"
                    className="py-3 text-xs text-muted-foreground"
                  >
                    {copy.none}
                  </p>
                ) : (
                  <EmptyState icon={<Brain />} title={copy.empty} action={add}>
                    {copy.emptyBody}
                  </EmptyState>
                )
              ) : (
                <>
                  <RowList>
                    {found.map((note) => (
                      <NoteRow
                        key={note.id}
                        note={note}
                        edit={() => setEditing(note)}
                        remove={() => setRemoving(note)}
                      />
                    ))}
                  </RowList>
                  {has_more && <Hint>{copy.more}</Hint>}
                </>
              )
            }
          </Loaded>
        </div>
      </MainColumn>
      {editing && (
        <NoteDialog
          note={editing === "new" ? null : editing}
          close={() => setEditing(undefined)}
        />
      )}
      {removing && (
        <RemoveDialog note={removing} close={() => setRemoving(undefined)} />
      )}
    </>
  );
}

function NoteRow({
  note,
  edit,
  remove,
}: {
  note: ShownNote;
  edit: () => void;
  remove: () => void;
}) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  return (
    <article className="flex items-start gap-3 py-3">
      <div className="grid min-w-0 flex-1 gap-1.5">
        <h2 className="text-[13px] font-semibold [overflow-wrap:anywhere]">
          {note.title}
        </h2>
        <p className="whitespace-pre-wrap text-[13px] leading-relaxed text-muted-foreground [overflow-wrap:anywhere]">
          {note.body}
        </p>
        <p className="flex flex-wrap items-center gap-x-2 gap-y-1 text-[11px] text-faint">
          {note.tags.map((tag) => (
            <Badge key={tag} tone="neutral">
              {tag}
            </Badge>
          ))}
          {note.updated_by_kind && <span>{copy.by[note.updated_by_kind]}</span>}
          <time dateTime={note.updated_at}>
            {formatDateTime(note.updated_at, locale)}
          </time>
          {note.source?.kind === "task" && (
            <Link
              to="/w/$ws/tasks/$task"
              params={{ ws: workspace.id, task: note.source.id }}
              className="underline underline-offset-2"
            >
              {copy.task}
            </Link>
          )}
        </p>
      </div>
      <div className="flex shrink-0">
        <Button
          type="button"
          variant="ghost"
          size="icon"
          aria-label={copy.edit(note.title)}
          onClick={edit}
        >
          <Pencil aria-hidden />
        </Button>
        <Button
          type="button"
          variant="ghost"
          size="icon"
          aria-label={copy.remove(note.title)}
          onClick={remove}
        >
          <Trash2 aria-hidden />
        </Button>
      </div>
    </article>
  );
}

function RemoveDialog({ note, close }: { note: ShownNote; close: () => void }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const remove = useMutation({
    mutationFn: () => api.memory.remove(workspace.id, note.id),
    onSuccess: async () => {
      close();
      await client.invalidateQueries({
        queryKey: [...workspaceKey(workspace.id), "memory"],
      });
    },
  });
  return (
    <ConfirmDialog
      title={copy.remove(note.title)}
      label={copy.removeAction}
      pending={remove.isPending}
      error={remove.error}
      confirm={() => remove.mutate()}
      close={close}
    >
      <p>{copy.removeBody}</p>
    </ConfirmDialog>
  );
}
