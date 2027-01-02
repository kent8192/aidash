import { useMutation } from "@tanstack/react-query";
import { api } from "../api/client";
import { ConfirmDialog } from "../components/form";
import { useCopy } from "../ui";
import { workspaceCopy } from "./copy";
import { useWorkspaceExit } from "./use-exit";

/** Deletes a Workspace once an administrator typed out its name. */
export const DeleteWorkspaceDialog = ({
  workspace,
  close,
}: {
  workspace: { id: string; label: string };
  close: () => void;
}) => {
  const copy = useCopy(workspaceCopy);
  const exit = useWorkspaceExit();
  const remove = useMutation({
    mutationFn: () => api.workspaces.remove(workspace.id),
    onSuccess: async () => {
      await exit(workspace.id);
      close();
    },
  });
  return (
    <ConfirmDialog
      title={copy.deleteTitle(workspace.label)}
      label={copy.deleteAction}
      typed={{ label: copy.deleteType, value: workspace.label }}
      pending={remove.isPending}
      error={remove.error}
      confirm={() => remove.mutate()}
      close={close}
    >
      <p>{copy.deleteBody}</p>
    </ConfirmDialog>
  );
};
