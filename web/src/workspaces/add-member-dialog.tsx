import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { Member, NewMember } from "../api/types";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { Check, formClass, Hint, Notice } from "../components/patterns";
import { NativeSelect } from "../components/ui/native-select";
import { memberName } from "../people";
import { Field, Modal, useCopy } from "../ui";
import { useWorkspace } from "./context";
import { workspaceCopy } from "./copy";
import { historyDisclosure } from "./model";

/** Lets someone of the Tenant into a Restricted Workspace. */
export const AddMemberDialog = ({
  members,
  close,
}: {
  /** Who is in it already. */
  members: Member[];
  close: () => void;
}) => {
  const copy = useCopy(workspaceCopy);
  const client = useQueryClient();
  const { workspace, identity } = useWorkspace();
  const tenant = useQuery(queries.tenantMembers(workspace.tenant_id));
  const [accepted, setAccepted] = useState(false);
  const add = useMutation({
    mutationFn: (body: NewMember) => api.members.add(workspace.id, body),
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.members(workspace.id));
    },
  });
  const disclosure = historyDisclosure(accepted);
  return (
    <Modal title={copy.addTitle} close={close}>
      <Loaded query={tenant}>
        {(people) => {
          // An administrator lets themselves in by joining, which is recorded.
          const others = people.filter(
            ({ identity_id }) =>
              identity_id !== identity &&
              !members.some((member) => member.identity_id === identity_id),
          );
          if (others.length === 0) return <Hint>{copy.addNobody}</Hint>;
          return (
            <form
              className={formClass}
              onSubmit={onSubmit((form) => {
                if (disclosure)
                  add.mutate({
                    identity_id: String(form.get("identity")),
                    ...disclosure,
                  });
              })}
            >
              <Field label={copy.addWho}>
                <NativeSelect name="identity" required defaultValue="">
                  <option value="">{copy.addChoose}</option>
                  {others.map((member) => (
                    <option key={member.identity_id} value={member.identity_id}>
                      {memberName(member)}
                    </option>
                  ))}
                </NativeSelect>
              </Field>
              <Notice tone="warning">
                <Check
                  required
                  checked={accepted}
                  onChange={(event) => setAccepted(event.target.checked)}
                >
                  {copy.addDisclosure}
                </Check>
              </Notice>
              <FormFooter
                label={copy.addAction}
                pending={add.isPending}
                disabled={!disclosure}
                error={add.error}
                cancel={close}
              />
            </form>
          );
        }}
      </Loaded>
    </Modal>
  );
};
