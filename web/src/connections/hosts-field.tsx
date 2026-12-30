import { useState } from "react";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, useCopy } from "../ui";
import { isDestination, parseList } from "./model";

const text = localized(
  {
    label: "Hosts it may reach",
    hint: "One per line, such as api.github.com.",
    invalid: (host: string) =>
      `“${host}” is not a host name. Leave out https:// and the path.`,
  },
  {
    label: "通信を許可するホスト",
    hint: "1 行に 1 つ書きます。例: api.github.com",
    invalid: (host) =>
      `「${host}」はホスト名ではありません。https:// やパスは付けないでください。`,
  },
);

/** The hosts a credential may go to, read from the form as `destinations`. */
export function HostsField({
  initial = [],
  onValid,
}: {
  initial?: string[];
  /** Whether every line names a host. */
  onValid: (valid: boolean) => void;
}) {
  const copy = useCopy(text);
  const [value, setValue] = useState(initial.join("\n"));
  const wrongIn = (hosts: string) =>
    parseList(hosts).find((host) => !isDestination(host));
  const wrong = wrongIn(value);
  return (
    <Field
      label={copy.label}
      hint={
        wrong ? (
          <span className="text-destructive">{copy.invalid(wrong)}</span>
        ) : (
          copy.hint
        )
      }
    >
      <Textarea
        name="destinations"
        required
        rows={3}
        value={value}
        aria-invalid={wrong !== undefined}
        spellCheck={false}
        className="font-mono"
        onChange={(event) => {
          setValue(event.target.value);
          onValid(wrongIn(event.target.value) === undefined);
        }}
      />
    </Field>
  );
}
