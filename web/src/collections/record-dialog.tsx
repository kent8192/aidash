import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { idempotentSender, statusOf } from "../api/errors";
import { queries } from "../api/queries";
import type { Collection, CollectionRecord, JsonObject } from "../api/types";
import { Conflict } from "../components/conflict";
import { FormFooter, onSubmit } from "../components/form";
import { JsonField } from "../components/json-field";
import { Alert, formClass, Notice } from "../components/patterns";
import { parseJsonObject, prettyJson } from "../json";
import { JsonView, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import {
  applyPatch,
  lostToNewerVersion,
  mergePatch,
  violationsOf,
} from "./model";

const text = localized(
  {
    add: "Add Record",
    edit: (version: number) => `Edit Record (v${version})`,
    data: "Payload (JSON)",
    dataHint: "Only modified fields are patched; removed keys will be deleted.",
    save: "Save",
    refused: "Record rejected by Collection validation rules:",
    gone: "This Record was deleted while you were editing.",
  },
  {
    add: "レコードを追加",
    edit: (version) => `レコードを編集（v${version}）`,
    data: "レコードデータ（JSON）",
    dataHint:
      "変更されたフィールドのみ差分送信されます。削除したキーは取り除かれます。",
    save: "保存",
    refused:
      "コレクションのバリデーションルールに違反しているため保存できません:",
    gone: "編集中にこのレコードは削除されました。",
  },
);

/** Creates a Record, or changes one version of it and no other. */
export const RecordDialog = ({
  collection,
  record,
  close,
}: {
  collection: Collection;
  record: CollectionRecord | null;
  close: () => void;
}) => {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const query = queries.records(workspace.id, collection.slug);
  /** The stored version these edits start from. */
  const [base, setBase] = useState(record);
  const [value, setValue] = useState(prettyJson(record?.data ?? {}));
  /** What is stored now when a save lost; `null` when it is gone. */
  const [stored, setStored] = useState<CollectionRecord | null>();
  const [send] = useState(() => idempotentSender());
  const data = parseJsonObject(value);
  const save = useMutation({
    mutationFn: async (after: JsonObject) => {
      if (!base)
        return send({ after }, (idempotency_key) =>
          api.collections.createRecord(workspace.id, collection.slug, {
            data: after,
            idempotency_key,
          }),
        );
      const patch = mergePatch(base.data, after);
      const expected_version = base.version;
      return send({ patch, expected_version }, (idempotency_key) =>
        api.collections.updateRecord(workspace.id, collection.slug, base.id, {
          patch,
          expected_version,
          idempotency_key,
        }),
      );
    },
    onSuccess: async () => {
      close();
      await client.invalidateQueries(query);
    },
    onError: async (error) => {
      if (!base || !(lostToNewerVersion(error) || statusOf(error) === 404))
        return;
      // Past the cache, which can still hold the version that lost.
      const records = await api.collections.allRecords(
        workspace.id,
        collection.slug,
      );
      setStored(records.find((entry) => entry.id === base.id) ?? null);
    },
  });
  const settle = (current: CollectionRecord, next: JsonObject) => {
    setBase(current);
    setValue(prettyJson(next));
    setStored(undefined);
    save.reset();
  };
  const violations = violationsOf(save.error);
  const unchanged =
    base !== null &&
    data !== undefined &&
    Object.keys(mergePatch(base.data, data)).length === 0;
  return (
    <Modal
      title={record ? copy.edit(base?.version ?? 0) : copy.add}
      close={close}
      wide
    >
      <form
        className={formClass}
        onSubmit={onSubmit(() => data && save.mutate(data))}
      >
        {stored === null && <Notice tone="warning">{copy.gone}</Notice>}
        {stored && base && (
          <Conflict
            keep={() =>
              settle(
                stored,
                applyPatch(stored.data, mergePatch(base.data, data ?? {})),
              )
            }
            take={() => settle(stored, stored.data)}
          >
            <JsonView value={stored.data} />
          </Conflict>
        )}
        <JsonField
          object
          label={copy.data}
          hint={copy.dataHint}
          rows={14}
          value={value}
          readOnly={stored !== undefined}
          onChange={setValue}
        />
        {violations.length > 0 && (
          <Alert>
            <p>{copy.refused}</p>
            <ul className="mt-1 list-disc pl-4">
              {violations.map((violation) => (
                <li key={`${violation.rule_id} ${violation.field_path}`}>
                  {violation.message}
                </li>
              ))}
            </ul>
          </Alert>
        )}
        <FormFooter
          label={copy.save}
          pending={save.isPending}
          disabled={!data || unchanged || stored !== undefined}
          error={
            stored === undefined && violations.length === 0 ? save.error : null
          }
          cancel={close}
        />
      </form>
    </Modal>
  );
};
