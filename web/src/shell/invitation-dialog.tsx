import { useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Notice } from "../components/patterns";
import { Input } from "../components/ui/input";
import { readInvitation } from "../tenants/invitation-link";
import { connectionOrigin } from "../transport";
import { Field, Modal, useCopy } from "../ui";
import { shellCopy } from "./copy";

/** Opens an invitation by its link, where nothing else opens links. */
export const InvitationDialog = ({
  close,
  opened,
}: {
  close: () => void;
  opened: () => void;
}) => {
  const copy = useCopy(shellCopy);
  const navigate = useNavigate();
  const [text, setText] = useState("");
  const read = readInvitation(text, connectionOrigin());
  return (
    <Modal title={copy.pasteInvitation} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit(() => {
          if (read.kind !== "here") return;
          opened();
          void navigate({
            to: "/invitations/$token",
            params: { token: read.token },
          });
        })}
      >
        <Field label={copy.invitationLink} hint={copy.invitationHint}>
          <Input
            type="url"
            required
            value={text}
            autoComplete="off"
            spellCheck={false}
            onChange={(event) => setText(event.target.value)}
          />
        </Field>
        {text.trim() !== "" && read.kind !== "here" && (
          <Notice role="status" tone="warning">
            {read.kind === "elsewhere"
              ? copy.invitationElsewhere(read.origin)
              : copy.invitationWrong}
          </Notice>
        )}
        <FormFooter
          label={copy.openInvitation}
          disabled={read.kind !== "here"}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
