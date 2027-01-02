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
    examples: "Test cases",
    help: "Every test case executes before saving. If any case fails to match, the Script is not saved.",
    shows: "Case name",
    input: "Input (JSON)",
    ends: "Expected result",
    output: "Match JSON output",
    error: "Fail with error message",
    expectedOutput: "Expected output (JSON)",
    expectedError: "Expected error text",
    add: "Add test case",
    remove: (number: number) => `Delete test case ${number}`,
  },
  {
    examples: "テストケース",
    help: "保存前に全テストケースが実行されます。1 件でも期待結果と一致しない場合は保存されません。",
    shows: "ケース名",
    input: "入力（JSON）",
    ends: "期待する結果",
    output: "指定の JSON 出力を返す",
    error: "指定のエラーで失敗する",
    expectedOutput: "期待出力（JSON）",
    expectedError: "期待エラーメッセージ",
    add: "テストケースを追加",
    remove: (number) => `テストケース ${number} を削除`,
  },
);

/** The runs that show a Script does what it says; there is always one. */
export const ExampleFields = ({
  examples: { rows, add, change, remove },
}: {
  examples: ReturnType<typeof useRows<ExampleDraft>>;
}) => {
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
};
