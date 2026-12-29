import { Copy } from "lucide-react";
import { toast } from "sonner";
import { localized, useCopy } from "../ui";
import { Button } from "./ui/button";
import { Input } from "./ui/input";

const text = localized(
  {
    copy: "Copy link",
    copied: "Copied",
    refused: "The browser did not allow it. Select the link and copy it.",
  },
  {
    copy: "リンクをコピー",
    copied: "コピーしました",
    refused: "ブラウザに拒否されました。リンクを選択してコピーしてください。",
  },
);

/** An address to hand to someone else, or to another service. */
export function CopyLink({ label, link }: { label: string; link: string }) {
  const copy = useCopy(text);
  const write = async () => {
    try {
      await navigator.clipboard.writeText(link);
      toast.success(copy.copied);
    } catch {
      // Refused, or not offered at all outside a secure origin.
      toast.error(copy.refused);
    }
  };
  return (
    <div className="flex min-w-0 items-center gap-2">
      <Input
        readOnly
        aria-label={label}
        value={link}
        className="font-mono text-xs"
        onFocus={(event) => event.target.select()}
      />
      <Button type="button" variant="outline" onClick={() => void write()}>
        <Copy aria-hidden />
        {copy.copy}
      </Button>
    </div>
  );
}
