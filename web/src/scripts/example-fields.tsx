import type { ReactNode } from "react";
import { JsonField } from "../components/json-field";
import { Group, Hint } from "../components/patterns";
import { AddRow, RemoveRow, type useRows } from "../components/rows";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { Field, localized, useCopy } from "../ui";
import type { ExampleDraft } from "./model";

const text = localized(
  {
    examples: "Examples",
    help: "Each one runs before the Script is saved. If one does not end as written, nothing is saved.",
    shows: "What it shows",
    input: "Input (JSON)",
    ends: "It should",
    output: "Return this output",
    error: "Fail with this message",
    expectedOutput: "Output (JSON)",
    expectedError: "Message",
    add: "Add an example",
    remove: (number: number) => `Remove example ${number}`,
  },
  {
    examples: "動作例",
    help: "保存の前に、それぞれを実際に実行します。1 つでも書いたとおりに終わらなければ、保存されません。",
    shows: "確かめること",
    input: "入力（JSON）",
    ends: "期待する結果",
    output: "この出力を返す",
    error: "このメッセージで失敗する",
    expectedOutput: "出力（JSON）",
    expectedError: "メッセージ",
    add: "例を追加",
    remove: (number) => `例 ${number} を削除`,
  },
);

/** The runs that show a Script does what it says; there is always one. */
export function ExampleFields({
  examples: { rows, add, change, remove },
}: {
  examples: ReturnType<typeof useRows<ExampleDraft>>;
}) {
  const copy = useCopy(text);
  const expected = (row: ExampleDraft, index: number): ReactNode =>
    row.ends === "output" ? (
      <JsonField
        label={copy.expectedOutput}
        rows={3}
        value={row.expected}
        onChange={(value) => change(index, { expected: value })}
      />
    ) : (
      <Field label={copy.expectedError}>
        <Input
          required
          value={row.expected}
          onChange={(event) => change(index, { expected: event.target.value })}
        />
      </Field>
    );
  return (
    <Group legend={copy.examples}>
      <Hint>{copy.help}</Hint>
      {rows.map((row, index) => (
        <div
          key={index}
          className="grid min-w-0 gap-3 border-l-2 border-border pl-3 sm:grid-cols-2"
        >
          <Field label={copy.shows}>
            <Input
              required
              value={row.name}
              autoComplete="off"
              onChange={(event) => change(index, { name: event.target.value })}
            />
          </Field>
          <div className="flex items-end gap-2">
            <Field label={copy.ends} className="flex-1">
              <NativeSelect
                value={row.ends}
                onChange={(event) =>
                  change(index, {
                    ends: event.target.value as ExampleDraft["ends"],
                    expected: "",
                  })
                }
              >
                <option value="output">{copy.output}</option>
                <option value="error">{copy.error}</option>
              </NativeSelect>
            </Field>
            <RemoveRow
              label={copy.remove(index + 1)}
              disabled={rows.length === 1}
              remove={() => remove(index)}
            />
          </div>
          <JsonField
            label={copy.input}
            rows={3}
            value={row.input}
            onChange={(input) => change(index, { input })}
          />
          {expected(row, index)}
        </div>
      ))}
      <AddRow
        label={copy.add}
        add={() => add({ name: "", input: "{}", ends: "output", expected: "" })}
      />
    </Group>
  );
}
