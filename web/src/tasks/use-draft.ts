import { workspaceKey } from "../api/queries";
import { useKept } from "../use-kept";
import { useWorkspace } from "../workspaces/context";

type TaskDraft = {
  request: string;
  /** Ids of the input files. */
  files: string[];
  /** Ids of the Agents picked by hand. */
  agents: string[];
};
const emptyDraft: TaskDraft = { request: "", files: [], agents: [] };

/** The Task that is being written in this Workspace. */
export const useTaskDraft = () => {
  const { workspace } = useWorkspace();
  const draft = useKept<TaskDraft>(
    [...workspaceKey(workspace.id), "task-draft"],
    emptyDraft,
  );
  return {
    draft: draft.value,
    setDraft: (change: (draft: TaskDraft) => TaskDraft) =>
      draft.write(change(draft.read())),
    clear: () => draft.write(emptyDraft),
  };
};
