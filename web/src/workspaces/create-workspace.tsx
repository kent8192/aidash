import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { NewWorkspace, WorkspaceAccess } from "../api/types";
import { CreditsField } from "../components/credits-field";
import { FormFooter, onSubmit } from "../components/form";
import { Check, formClass, Hint } from "../components/patterns";
import { Input } from "../components/ui/input";
import { parseCredits } from "../format";
import { useTenant } from "../tenants/context";
import { isOnePlace } from "../tenants/model";
import { Field, Modal, useCopy } from "../ui";
import { AccessField } from "./access-field";
import { workspaceCopy } from "./copy";

/** Makes another Workspace inside the Tenant at hand. */
export function CreateWorkspaceDialog({
  close,
  onCreated,
}: {
  close: () => void;
  onCreated: () => void;
}) {
  const copy = useCopy(workspaceCopy);
  const client = useQueryClient();
  const navigate = useNavigate();
  const { tenant, workspaces } = useTenant();
  const shared = tenant.kind === "shared";
  const [access, setAccess] = useState<WorkspaceAccess>("open");
  const create = useMutation({
    mutationFn: (body: NewWorkspace) => api.workspaces.create(tenant.id, body),
    onSuccess: async (workspace) => {
      client.setQueryData(queries.workspaces().queryKey, (known) => [
        ...(known ?? []),
        workspace,
      ]);
      onCreated();
      await navigate({ to: "/w/$ws/tasks", params: { ws: workspace.id } });
    },
  });
  return (
    <Modal title={copy.create} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit((form) => {
          const budget = parseCredits(String(form.get("budget") ?? ""));
          create.mutate({
            label: String(form.get("label")).trim(),
            ...(shared && { access_mode: access }),
            dreaming_enabled: form.get("dreaming") === "on",
            ...(budget !== null && { monthly_budget_nanocredits: budget }),
          });
        })}
      >
        <Hint>{copy.createIn(tenant.label)}</Hint>
        <Field label={copy.name}>
          <Input name="label" required maxLength={80} autoComplete="off" />
        </Field>
        {shared && <AccessField value={access} onChange={setAccess} />}
        {/* Beside a single Workspace its limit is the one of the Tenant. */}
        {!isOnePlace(tenant.kind, workspaces) && (
          <CreditsField
            name="budget"
            label={copy.budget}
            hint={copy.budgetHint}
          />
        )}
        <div className="grid gap-1">
          <Check name="dreaming" defaultChecked={!shared}>
            {copy.dreamingOn}
          </Check>
          <Hint className="pl-[22px]">
            {shared ? copy.dreamingShared : copy.dreamingPersonal}
          </Hint>
        </div>
        <FormFooter
          label={copy.createAction}
          pending={create.isPending}
          error={create.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
