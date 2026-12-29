import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
import { api } from "../api/client";
import { queries } from "../api/queries";
import { FormFooter, onSubmit } from "../components/form";
import { formClass, Hint } from "../components/patterns";
import { Input } from "../components/ui/input";
import { Field, Modal, useCopy } from "../ui";
import { workspaceCopy } from "./copy";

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
  const create = useMutation({
    mutationFn: (label: string) => api.workspaces.create({ label }),
    onSuccess: async (workspace) => {
      client.setQueryData(queries.workspaces().queryKey, (known) => [
        ...(known ?? []),
        workspace,
      ]);
      onCreated();
      await navigate({ to: "/w/$ws/settings", params: { ws: workspace.id } });
    },
  });
  return (
    <Modal title={copy.create} close={close}>
      <form
        className={formClass}
        onSubmit={onSubmit((form) =>
          create.mutate(String(form.get("label")).trim()),
        )}
      >
        <Hint>{copy.createBody}</Hint>
        <Field label={copy.name}>
          <Input name="label" required maxLength={80} autoComplete="off" />
        </Field>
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
