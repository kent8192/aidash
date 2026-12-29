import type { ReactNode } from "react";
import { creditsInput } from "../format";
import { Field } from "../ui";
import { Input } from "./ui/input";

/** An amount of credits; left empty it sets no limit. */
export function CreditsField({
  name,
  label,
  hint,
  initial = null,
}: {
  name: string;
  label: string;
  hint?: ReactNode;
  initial?: number | null;
}) {
  return (
    <Field label={label} hint={hint}>
      <Input
        name={name}
        type="number"
        inputMode="decimal"
        min={0.01}
        step="any"
        defaultValue={creditsInput(initial)}
      />
    </Field>
  );
}
