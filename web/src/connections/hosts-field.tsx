import { useState } from "react";
import { Textarea } from "../components/ui/textarea";
import { Field, localized, useCopy } from "../ui";
import { isDestination, parseList } from "./model";

const text = localized(
  {
    label: "Allowed destination hosts",
    hint: "One hostname per line (e.g. api.github.com).",
    invalid: (host: string) =>
      `"${host}" isn't a valid hostname. Omit the protocol (https://) and path.`,
  },
  {
    label: "許可する宛先ホスト",
    hint: "1 行に 1 つホスト名を入力してください（例: api.github.com）。",
    invalid: (host) =>
      `「${host}」は有効なホスト名ではありません。https:// やパスを含めずに入力してください。`,
  },
);

/** The hosts a credential may go to, read from the form as `destinations`. */
export const HostsField = ({
  initial = [],
  onValid,
}: {
  initial?: string[];
  /** Whether every line names a host. */
  onValid: (valid: boolean) => void;
}) => {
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
};
