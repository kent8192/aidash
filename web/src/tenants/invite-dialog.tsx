import { useMutation } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import type { NewInvitation } from "../api/types";
import { CopyField } from "../components/copy-field";
import { FormFooter, onSubmit } from "../components/form";
import {
  Check,
  Facts,
  formClass,
  Group,
  Hint,
  Notice,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { NativeSelect } from "../components/ui/native-select";
import { formatDateTime } from "../format";
import { connectionOrigin } from "../transport";
import { Field, Modal, useCopy, useI18n } from "../ui";
import { historyDisclosure, orderWorkspaces } from "../workspaces/model";
import { useTenant } from "./context";
import { tenantCopy } from "./copy";
import { assignsRoles } from "./model";

/** An administrator invites a person after confirming what they will read. */
export const InviteDialog = ({ close }: { close: () => void }) => {
  const copy = useCopy(tenantCopy);
  const { locale } = useI18n();
  const { tenant, workspaces } = useTenant();
  const [accepted, setAccepted] = useState(false);
  const invite = useMutation({
    mutationFn: (body: NewInvitation) =>
      api.invitations.create(tenant.id, body),
  });
  const restricted = orderWorkspaces(workspaces).filter(
    ({ access_mode }) => access_mode === "restricted",
  );
  const disclosure = historyDisclosure(accepted);
  if (invite.data) {
    const link = `${connectionOrigin()}/invitations/${encodeURIComponent(invite.data.token)}`;
    return (
      <Modal title={copy.inviteTitle} close={close}>
        <CopyField label={copy.inviteReady} value={link} />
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
          if (!disclosure) return;
          const workspace_ids = form.getAll("workspace").map(String);
          invite.mutate({
            role: form.get("role") === "admin" ? "admin" : "member",
            ...(workspace_ids.length > 0 && { workspace_ids }),
            ...disclosure,
          });
        })}
      >
        <Field label={copy.inviteRole} hint={copy.rolesHelp}>
          <NativeSelect name="role" defaultValue="member">
            <option value="member">{copy.roles.member}</option>
            {assignsRoles(tenant) && (
              <option value="admin">{copy.roles.admin}</option>
            )}
          </NativeSelect>
        </Field>
        {restricted.length > 0 && (
          <Group legend={copy.inviteRestricted}>
            {restricted.map((workspace) => (
              <Check key={workspace.id} name="workspace" value={workspace.id}>
                {workspace.label}
              </Check>
            ))}
            <Hint>{copy.inviteOpenOnly}</Hint>
          </Group>
        )}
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
};
