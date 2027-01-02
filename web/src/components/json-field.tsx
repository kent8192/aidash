import type { ReactNode } from "react";
import { parseJson, parseJsonObject } from "../json";
import { Field, localized, useCopy } from "../ui";
import { Textarea } from "./ui/textarea";

const text = localized(
  {
    notJson: "Enter valid JSON syntax.",
    notObject: "Must be a valid JSON object ({…}).",
  },
  {
    notJson: "有効な JSON 形式で入力してください。",
    notObject: "JSON オブジェクト（{…}）形式で入力してください。",
  },
);

/** A box for JSON that says when what was typed is none. */
export const JsonField = ({
  label,
  hint,
  object = false,
  rows,
  value,
  readOnly,
  onChange,
}: {
  label: string;
  hint?: ReactNode;
  /** Whether only an object will do. */
  object?: boolean;
  rows: number;
  value: string;
  readOnly?: boolean;
  onChange: (value: string) => void;
}) => {
  const copy = useCopy(text);
  const wrong =
    value.trim() !== "" &&
    (object ? parseJsonObject : parseJson)(value) === undefined;
  return (
    <Field
      label={label}
      hint={
        wrong ? (
          <span className="text-destructive">
            {object ? copy.notObject : copy.notJson}
          </span>
        ) : (
          hint
        )
      }
    >
      <Textarea
        required
        rows={rows}
        value={value}
        aria-invalid={wrong}
        readOnly={readOnly}
        spellCheck={false}
        className="min-h-0 font-mono text-xs"
        onChange={(event) => onChange(event.target.value)}
      />
    </Field>
  );
};
