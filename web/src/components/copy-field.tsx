import { Copy } from "lucide-react";
import { toast } from "sonner";
import { Field, localized, useCopy } from "../ui";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

const text = localized(
  {
    copy: "Copy",
    copied: "Copied to clipboard",
    refused: "Clipboard access denied. Select the text and copy manually.",
  },
  {
    copy: "コピー",
    copied: "クリップボードにコピーしました",
    refused:
      "クリップボードへのアクセスが拒否されました。手動で選択してコピーしてください。",
  },
);

/** A value to hand to someone else, or to enter in another service. */
export const CopyField = ({
  label,
  value,
}: {
  label: string;
  value: string;
}) => {
  const copy = useCopy(text);
  const write = async () => {
    try {
      await navigator.clipboard.writeText(value);
      toast.success(copy.copied);
    } catch {
      // Refused, or not offered at all outside a secure origin.
      toast.error(copy.refused);
    }
  };
  return (
    <div className="flex min-w-0 items-end gap-2">
      <Field label={label} className="flex-1">
        <Input
          readOnly
          value={value}
          className="font-mono text-xs"
          onFocus={(event) => event.target.select()}
        />
      </Field>
      <Button
        type="button"
        variant="outline"
        aria-label={`${copy.copy}: ${label}`}
        onClick={() => void write()}
      >
        <Copy aria-hidden />
        {copy.copy}
      </Button>
    </div>
  );
};
