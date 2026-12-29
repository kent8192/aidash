import { useMutation } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import type { HistoryDisclosure } from "../api/types";
import { CopyLink } from "../components/copy-link";
import { FormFooter, onSubmit } from "../components/form";
import { Check, Facts, formClass, Hint, Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { formatDateTime } from "../format";
import { connectionOrigin } from "../transport";
import { Field, Modal, useCopy, useI18n } from "../ui";
import { useWorkspace } from "./context";
import { workspaceCopy } from "./copy";
import { historyDisclosure } from "./model";

/** The Owner invites one person after confirming what they will read. */
export function InviteDialog({ close }: { close: () => void }) {
  const copy = useCopy(workspaceCopy);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const [accepted, setAccepted] = useState(false);
  const invite = useMutation({
    mutationFn: (body: { email: string } & HistoryDisclosure) =>
      api.members.invite(workspace.id, body),
  });
  const disclosure = historyDisclosure(accepted);
  if (invite.data) {
    const link = `${connectionOrigin()}/invitations/${encodeURIComponent(invite.data.token)}`;
    return (
      <Modal title={copy.inviteTitle} close={close}>
        <p className="text-[13px] font-medium">{copy.inviteReady}</p>
        <CopyLink label={copy.inviteReady} link={link} />
        <Hint>{copy.inviteOnce}</Hint>
        <Facts
          items={[
            [
              copy.inviteExpires,
              formatDateTime(invite.data.expires_at, locale),
            ],
          ]}
        />
        <Button type="button" className="justify-self-end" onClick={close}>
          {copy.done}
        </Button>
      </Modal>
    );
  }
  return (
    <Modal title={copy.inviteTitle} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit((form) => {
          if (disclosure)
            invite.mutate({
              email: String(form.get("email")).trim(),
              ...disclosure,
            });
        })}
      >
        <Field label={copy.email}>
          <Input name="email" type="email" required autoComplete="off" />
        </Field>
        <Notice tone="warning">
          <Check
            required
            checked={accepted}
            onChange={(event) => setAccepted(event.target.checked)}
          >
            {copy.inviteDisclosure}
          </Check>
        </Notice>
        <Hint>{copy.inviteHint}</Hint>
        <FormFooter
          label={copy.inviteAction}
          pending={invite.isPending}
          disabled={!disclosure}
          error={invite.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
