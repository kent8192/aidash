import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { statusOf } from "../api/errors";
import { workspaceKey } from "../api/queries";
import type { FoundNote } from "../api/types";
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
    add: "Create note",
    edit: "Edit note",
    title: "Title",
    body: "Content",
    bodyHint:
      "Record one concrete takeaway and when it applies. Never include secrets or credentials.",
    tags: "Tags",
    tagsHint: "Optional, comma-separated.",
    tagsInvalid: `Up to ${TAGS_MAX} tags, maximum ${TAG_MAX} characters each.`,
    save: "Save note",
    deleted:
      "This note was deleted while you were editing. Your draft remains visible so you can copy it.",
  },
  {
    add: "ノートを作成",
    edit: "ノートを編集",
    title: "タイトル",
    body: "本文",
    bodyHint:
      "再利用したい要点と適用条件を簡潔に記載してください。認証情報やシークレットは書かないでください。",
    tags: "タグ",
    tagsHint: "任意（カンマ区切り）。",
    tagsInvalid: `タグは最大 ${TAGS_MAX} 個、各 ${TAG_MAX} 文字以内にしてください。`,
    save: "保存",
    deleted:
      "編集中にこのノートは削除されました。入力中の内容は残っているため、必要に応じてコピーしてください。",
  },
);

/** Writes a new note, or changes the one that is given. */
export const NoteDialog = ({
  note,
  close,
}: {
  note: FoundNote | null;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  // The stored note these edits start from; saving replaces no other revision.
  const [base, setBase] = useState(note);
  const [title, setTitle] = useState(noteDraft(note).title);
  const [body, setBody] = useState(noteDraft(note).body);
  const [tagText, setTagText] = useState(noteDraft(note).tags.join(", "));
  /** What is stored now when a save lost; `null` when the note is gone. */
  const [stored, setStored] = useState<FoundNote | null>();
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
  const settle = (current: FoundNote) => {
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
};
