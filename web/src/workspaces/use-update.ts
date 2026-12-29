import { useMutation, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { Workspace, WorkspacePatch } from "../api/types";
import { useCopy } from "../ui";
import { workspaceCopy } from "./copy";

/** Saves Workspace settings and shows the answer everywhere at once. */
export function useWorkspaceUpdate(workspace: Workspace) {
  const copy = useCopy(workspaceCopy);
  const client = useQueryClient();
  return useMutation({
    mutationFn: (patch: WorkspacePatch) =>
      api.workspaces.update(workspace.id, patch),
    onSuccess(updated) {
      client.setQueryData(queries.workspaces().queryKey, (known) =>
        known?.map((entry) => (entry.id === updated.id ? updated : entry)),
      );
      // A new Budget also changes what is left of it.
      void client.invalidateQueries(queries.usage(workspace.id));
      toast.success(copy.saved);
    },
  });
}
