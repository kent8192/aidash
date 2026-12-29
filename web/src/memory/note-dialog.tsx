import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { statusOf } from "../api/errors";
import { workspaceKey } from "../api/queries";
import type { MemoryNote } from "../api/types";
import { Conflict } from "../components/conflict";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Notice, Pre } from "../components/patterns";
import { Input } from "../components/ui/input";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { noteDraft, parseTags, TAG_MAX, TAGS_MAX, TITLE_MAX } from "./model";

const text = localized(
  {
    add: "New note",
    edit: "Edit note",
    title: "Title",
    body: "Note",
    bodyHint:
      "State one thing worth remembering, and when it applies. Never write credentials here.",
    tags: "Tags",
    tagsHint: "Optional, separated by commas.",
    tagsInvalid: `At most ${TAGS_MAX} tags of ${TAG_MAX} characters each.`,
    save: "Save note",
    deleted:
      "This note was deleted while you were editing. Your text is still here to copy.",
  },
  {
    add: "新しいノート",
    edit: "ノートを編集",
    title: "タイトル",
    body: "内容",
    bodyHint:
      "覚えておきたいことを 1 つと、それがどんなときに役立つかを書いてください。認証情報は書かないでください。",
    tags: "タグ",
    tagsHint: "省略できます。カンマで区切ります。",
    tagsInvalid: `タグは ${TAGS_MAX} 個まで、1 つ ${TAG_MAX} 文字までです。`,
    save: "ノートを保存",
    deleted:
      "編集している間に、このノートは削除されました。入力した文章は残っているので、必要ならコピーしてください。",
  },
);

/** Writes a new note, or changes the one that is given. */
export function NoteDialog({
  note,
  close,
}: {
  note: MemoryNote | null;
  close: () => void;
}) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  // The stored note these edits start from; saving replaces no other revision.
  const [base, setBase] = useState(note);
  const [title, setTitle] = useState(noteDraft(note).title);
  const [body, setBody] = useState(noteDraft(note).body);
  const [tagText, setTagText] = useState(noteDraft(note).tags.join(", "));
  /** What is stored now when a save lost; `null` when the note is gone. */
  const [stored, setStored] = useState<MemoryNote | null>();
  const tags = parseTags(tagText);
  const tagsFit =
    tags.length <= TAGS_MAX && tags.every((tag) => tag.length <= TAG_MAX);
  const save = useMutation({
    mutationFn: () => {
      const draft = { title: title.trim(), body: body.trim(), tags };
      return base
        ? api.memory.update(workspace.id, base.id, {
            ...draft,
            expected_revision: base.revision,
          })
        : api.memory.create(workspace.id, draft);
    },
    onSuccess: async () => {
      close();
      await client.invalidateQueries({
        queryKey: [...workspaceKey(workspace.id), "memory"],
      });
    },
    onError: async (error) => {
      if (!base || ![404, 409].includes(statusOf(error) ?? 0)) return;
      // Past the cache, which can still hold the revision that lost.
      const notes = await api.memory.list(workspace.id);
      setStored(notes.find((entry) => entry.id === base.id) ?? null);
    },
  });
  const settle = (current: MemoryNote) => {
    setBase(current);
    setStored(undefined);
    save.reset();
  };
  return (
    <Modal title={note ? copy.edit : copy.add} close={close} wide>
      <form className={formClass} onSubmit={onSubmit(() => save.mutate())}>
        {stored === null && <Notice tone="warning">{copy.deleted}</Notice>}
        {stored && (
          <Conflict
            keep={() => settle(stored)}
            take={() => {
              settle(stored);
              setTitle(stored.title);
              setBody(stored.body);
              setTagText(stored.tags.join(", "));
            }}
          >
            <p className="font-semibold text-foreground">{stored.title}</p>
            <Pre>{stored.body}</Pre>
          </Conflict>
        )}
        <Field label={copy.title}>
          <Input
            required
            maxLength={TITLE_MAX}
            value={title}
            autoComplete="off"
            onChange={(event) => setTitle(event.target.value)}
          />
        </Field>
        <Field label={copy.body} hint={copy.bodyHint}>
          <Textarea
            required
            rows={9}
            value={body}
            onChange={(event) => setBody(event.target.value)}
          />
        </Field>
        <Field
          label={copy.tags}
          hint={
            tagsFit ? (
              copy.tagsHint
            ) : (
              <span className="text-destructive">{copy.tagsInvalid}</span>
            )
          }
        >
          <Input
            value={tagText}
            autoComplete="off"
            aria-invalid={!tagsFit}
            onChange={(event) => setTagText(event.target.value)}
          />
        </Field>
        <FormFooter
          label={copy.save}
          pending={save.isPending}
          disabled={
            stored !== undefined || !title.trim() || !body.trim() || !tagsFit
          }
          error={stored === undefined ? save.error : null}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
