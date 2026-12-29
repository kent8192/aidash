import type { ReactNode } from "react";
import { parseJson, parseJsonObject } from "../json";
import { Field, localized, useCopy } from "../ui";
import { Textarea } from "./ui/textarea";

const text = localized(
  {
    notJson: "This is not JSON.",
    notObject: "This is not a JSON object.",
  },
  {
    notJson: "JSON として読み取れません。",
    notObject: "JSON のオブジェクトとして読み取れません。",
  },
);

/** A box for JSON that says when what was typed is none. */
export function JsonField({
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
}) {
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
}
