import { createContext, useContext } from "react";
import type { Artifact, ArtifactRef, TaskDetail } from "../api/types";

type TaskValue = {
  task: TaskDetail;
  /** Whether the Task can still change. */
  open: boolean;
  /** Whether the signed-in person asked for it. Only they change its Goal. */
  requester: boolean;
  runName: (id: string) => string;
  personName: (id: string) => string;
  /** A Run or a person of the Workspace, or `null` for any other id. */
  mentionName: (id: string) => string | null;
  artifacts: Artifact[];
  showArtifact: (ref: ArtifactRef) => void;
  /** Opens the Goal for revision, starting from `text` when some is given. */
  reviseGoal: (text?: string) => void;
};
export const TaskContext = createContext<TaskValue | null>(null);
/** The Task the address names; every view inside its page has one. */
export function useTask(): TaskValue {
  const value = useContext(TaskContext);
  if (!value) throw new Error("useTask needs a Task page");
  return value;
}
