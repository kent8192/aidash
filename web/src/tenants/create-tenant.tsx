import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { NewTenant } from "../api/types";
import { CreditsField } from "../components/credits-field";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Hint } from "../components/patterns";
import { Input } from "../components/ui/input";
import { parseCredits } from "../format";
import { Field, Modal, useCopy } from "../ui";
import { tenantCopy } from "./copy";

export function CreateTenantDialog({
  close,
  onCreated,
}: {
  close: () => void;
  onCreated: () => void;
}) {
  const copy = useCopy(tenantCopy);
  const client = useQueryClient();
  const navigate = useNavigate();
  const create = useMutation({
    mutationFn: (body: NewTenant) => api.tenants.create(body),
    onSuccess: async ({ tenant, default_workspace }) => {
      client.setQueryData(queries.tenants().queryKey, (known) => [
        ...(known ?? []),
        tenant,
      ]);
      client.setQueryData(queries.workspaces().queryKey, (known) => [
        ...(known ?? []),
        default_workspace,
      ]);
      onCreated();
      await navigate({
        to: "/w/$ws/tasks",
        params: { ws: default_workspace.id },
      });
    },
  });
  return (
    <Modal title={copy.create} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit((form) => {
          const budget = parseCredits(String(form.get("budget")));
          create.mutate({
            label: String(form.get("label")).trim(),
            ...(budget !== null && { monthly_budget_nanocredits: budget }),
          });
        })}
      >
        <Hint>{copy.createBody}</Hint>
        <Field label={copy.name}>
          <Input name="label" required maxLength={80} autoComplete="off" />
        </Field>
        <CreditsField
          name="budget"
          label={copy.budget}
          hint={copy.creditsHint}
        />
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
