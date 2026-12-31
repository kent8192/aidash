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
import { EmptyState, Hint, RowList } from "../components/patterns";
import { SearchInput } from "../components/search-input";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useDebounced } from "../use-debounced";
import { useWorkspace } from "../workspaces/context";
import { DreamingToggle } from "../workspaces/dreaming-toggle";
import type { ShownNote } from "./model";
import { NoteDialog } from "./note-dialog";

const text = localized<{
  about: string;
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
    about:
      "Reusable suggestions retrieved on demand via Memory Lookup. Notes are never auto-injected at Run start, carry no authority to alter Goals or permissions, and are treated equally regardless of author.",
    add: "Create note",
    search: "Search Memory notes",
    none: "No notes match your search.",
    more: "Additional notes matched. Add keywords to narrow results.",
    empty: "No Memory notes yet",
    emptyBody:
      "Capture reusable context so future Tasks don't repeat the same investigation.",
    by: {
      person: "Edited by member",
      agent: "Edited by Agent",
      dreaming: "Extracted by Dreaming",
    },
    task: "Origin Task",
    edit: (title) => `Edit ${title}`,
    remove: (title) => `Delete ${title}`,
    removeAction: "Delete note",
    removeBody: "This note will be permanently removed from Memory Lookup.",
  },
  {
    about:
      "エージェントが必要なときに Memory Lookup で参照する再利用可能な提案ノートです。Run 開始時に自動注入されることはなく、作成元にかかわらず対等な参考情報として扱われます。",
    add: "ノートを作成",
    search: "メモリノートを検索",
    none: "条件に一致するノートがありません。",
    more: "さらに一致するノートがあります。キーワードを追加して絞り込んでください。",
    empty: "メモリノートはまだありません",
    emptyBody:
      "今後のタスクで同じ調査を繰り返さないよう、再利用したい知見を記録できます。",
    by: {
      person: "メンバーが更新",
      agent: "エージェントが更新",
      dreaming: "Dreaming が抽出",
    },
    task: "抽出元タスク",
    edit: (title) => `${title} を編集`,
    remove: (title) => `${title} を削除`,
    removeAction: "ノートを削除",
    removeBody:
      "このノートは Memory Lookup から完全に除外されます。元に戻せません。",
  },
);

/** The notes that Agents look up, and whether Aidash adds to them itself. */
export const MemorySection = () => {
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
      <div className="grid gap-3">
        <Hint>{copy.about}</Hint>
        <DreamingToggle />
      </div>
      <div className="grid min-w-0 gap-3">
        <div className="flex min-w-0 gap-2">
          <SearchInput
            label={copy.search}
            value={typed}
            className="flex-1"
            onChange={(event) => setTyped(event.target.value)}
          />
          {add}
        </div>
        <Loaded query={notes}>
          {({ notes: found, has_more }) =>
            found.length === 0 ? (
              query ? (
                <p role="status" className="py-3 text-xs text-muted-foreground">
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
};

const NoteRow = ({
  note,
  edit,
  remove,
}: {
  note: ShownNote;
  edit: () => void;
  remove: () => void;
}) => {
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
};

const RemoveDialog = ({
  note,
  close,
}: {
  note: ShownNote;
  close: () => void;
}) => {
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
};
