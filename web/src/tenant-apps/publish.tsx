import { useId, useState, type FormEvent } from "react";
import { Alert, Check, Hint, formClass } from "../components/patterns";
import { Button } from "../components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "../components/ui/dialog";
import { Input } from "../components/ui/input";
import { useI18n } from "../ui";
import { tenantAppsCopy } from "./copy";
import type { AppVersion } from "./model";

export type PublishAppInput = {
  author: string;
  customizable: boolean;
  idempotency_key: string;
};

/** Publishes one of the Tenant's own app versions to the Marketplace. */
export function PublishDialog({
  version,
  publish,
  onClose,
}: {
  version: AppVersion;
  publish: (input: PublishAppInput) => Promise<void>;
  onClose: () => void;
}) {
  const { locale } = useI18n();
  const copy = tenantAppsCopy[locale];
  const id = useId();
  // A retry after a lost answer is the same publication.
  const [key] = useState(() => crypto.randomUUID());
  const [author, setAuthor] = useState("");
  const [customizable, setCustomizable] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  const submit = async (event: FormEvent) => {
    event.preventDefault();
    if (busy || !author.trim()) return;
    setBusy(true);
    setError("");
    try {
      await publish({
        author: author.trim(),
        customizable,
        idempotency_key: key,
      });
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
      setBusy(false);
    }
  };

  return (
    <Dialog open onOpenChange={(shown) => !shown && !busy && onClose()}>
      <DialogContent closeLabel={copy.close}>
        <DialogHeader>
          <DialogTitle>{copy.publishTitle}</DialogTitle>
          <DialogDescription>
            <span className="font-mono">
              {version.id}@{version.version}
            </span>
          </DialogDescription>
        </DialogHeader>
        <form className={formClass} onSubmit={(event) => void submit(event)}>
          <Hint>{copy.publishHelp}</Hint>
          <div className="grid gap-1.5">
            <label
              htmlFor={`${id}-author`}
              className="text-xs font-medium text-muted-foreground"
            >
              {copy.publishAuthor}
            </label>
            <Input
              id={`${id}-author`}
              value={author}
              maxLength={256}
              required
              disabled={busy}
              onChange={(event) => setAuthor(event.target.value)}
            />
          </div>
          <Check
            checked={customizable}
            disabled={busy}
            onChange={(event) => setCustomizable(event.target.checked)}
          >
            {copy.publishCustomizable}
          </Check>
          {error && <Alert>{error}</Alert>}
          <DialogFooter>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              disabled={busy}
              onClick={onClose}
            >
              {copy.cancel}
            </Button>
            <Button type="submit" size="sm" disabled={busy || !author.trim()}>
              {busy ? copy.publishing : copy.publish}
            </Button>
          </DialogFooter>
        </form>
      </DialogContent>
    </Dialog>
  );
}
