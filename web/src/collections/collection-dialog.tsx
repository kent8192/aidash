import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { RuleKind } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Group, Hint, pairClass } from "../components/patterns";
import { AddRow, RemoveRow, useRows } from "../components/rows";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Field, localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { ruleWords, valueTypes, type ValueType } from "./copy";
import { SLUG_PATTERN } from "./model";

const text = localized(
  {
    title: "Create Collection",
    label: "Display name",
    slug: "Slug",
    slugHint:
      "Identifier for Scripts and Agents (lowercase letters, digits, _ or -, starting with a letter). Cannot be changed later.",
    rules: "Validation rules",
    rulesHint: "Enforced on every write across users, Agents, and Scripts.",
    field: "Field path",
    rule: "Constraint",
    target: "Target Collection",
    addRule: "Add rule",
    removeRule: (number: number) => `Delete rule ${number}`,
    create: "Create Collection",
  },
  {
    title: "コレクションを作成",
    label: "表示名",
    slug: "スラッグ",
    slugHint:
      "スクリプトやエージェントから参照する識別子です（英小文字始まり、英小文字・数字・_・-）。作成後は変更できません。",
    rules: "バリデーションルール",
    rulesHint:
      "人・エージェント・スクリプトのすべての書き込みに対して強制されます。",
    field: "フィールドパス",
    rule: "制約",
    target: "参照先コレクション",
    addRule: "ルールを追加",
    removeRule: (number) => `ルール ${number} を削除`,
    create: "コレクションを作成",
  },
);

type Kind = "required" | "unique" | "reference" | ValueType;
type Draft = { field: string; kind: Kind; target: string };
const ruleOf = ({
  field,
  kind,
  target,
}: Draft): {
  field_path: string;
  kind: RuleKind;
} => {
  const field_path = field.trim();
  switch (kind) {
    case "required":
    case "unique":
      return { field_path, kind };
    case "reference":
      return {
        field_path,
        kind: { reference: { target_collection_id: target } },
      };
    default:
      return { field_path, kind: { type: kind } };
  }
};

export const CollectionDialog = ({ close }: { close: () => void }) => {
  const copy = useCopy(text);
  const words = useCopy(ruleWords);
  const client = useQueryClient();
  const navigate = useNavigate();
  const { workspace } = useWorkspace();
  const others = useQuery(queries.collections(workspace.id)).data ?? [];
  const { rows, add, change, remove } = useRows<Draft>(() => []);
  const create = useMutation({
    mutationFn: (form: FormData) => {
      const value = (name: string) => String(form.get(name)).trim();
      return api.collections.create(workspace.id, {
        label: value("label"),
        slug: value("slug"),
        rules: rows.map(ruleOf),
      });
    },
    onSuccess: async ({ slug }) => {
      await client.invalidateQueries(queries.collections(workspace.id));
      await navigate({
        to: "/w/$ws/library/collections/$slug",
        params: { ws: workspace.id, slug },
      });
    },
  });
  return (
    <Modal title={copy.title} close={close} wide>
      <form
        className={formClass}
        onSubmit={onSubmit((form) => create.mutate(form))}
      >
        <div className={pairClass}>
          <Field label={copy.label}>
            <Input name="label" required maxLength={80} autoComplete="off" />
          </Field>
          <Field label={copy.slug} hint={copy.slugHint}>
            <Input
              name="slug"
              required
              pattern={SLUG_PATTERN}
              title={copy.slugHint}
              autoComplete="off"
              spellCheck={false}
              className="font-mono"
            />
          </Field>
        </div>
        <Group legend={copy.rules}>
          <Hint>{copy.rulesHint}</Hint>
          {rows.map((rule, index) => (
            <div key={index} className="flex min-w-0 flex-wrap items-end gap-2">
              <Field label={copy.field} className="min-w-32 flex-1">
                <Input
                  required
                  value={rule.field}
                  autoComplete="off"
                  spellCheck={false}
                  className="font-mono"
                  onChange={(event) =>
                    change(index, { field: event.target.value })
                  }
                />
              </Field>
              <Field label={copy.rule} className="min-w-40 flex-1">
                <NativeSelect
                  value={rule.kind}
                  onChange={(event) =>
                    change(index, { kind: event.target.value as Kind })
                  }
                >
                  <option value="required">{words.required}</option>
                  <option value="unique">{words.unique}</option>
                  {valueTypes.map((type) => (
                    <option key={type} value={type}>
                      {words.types[type]}
                    </option>
                  ))}
                  {others.length > 0 && (
                    <option value="reference">{words.reference}</option>
                  )}
                </NativeSelect>
              </Field>
              {rule.kind === "reference" && (
                <Field label={copy.target} className="min-w-40 flex-1">
                  <NativeSelect
                    value={rule.target}
                    onChange={(event) =>
                      change(index, { target: event.target.value })
                    }
                  >
                    {others.map((collection) => (
                      <option key={collection.id} value={collection.id}>
                        {collection.label}
                      </option>
                    ))}
                  </NativeSelect>
                </Field>
              )}
              <RemoveRow
                label={copy.removeRule(index + 1)}
                remove={() => remove(index)}
              />
            </div>
          ))}
          <AddRow
            label={copy.addRule}
            add={() =>
              add({ field: "", kind: "required", target: others[0]?.id ?? "" })
            }
          />
        </Group>
        <FormFooter
          label={copy.create}
          pending={create.isPending}
          error={create.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
