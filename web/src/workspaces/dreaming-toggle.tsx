import { Check, Hint, Sentences } from "../components/patterns";
import { useCopy } from "../ui";
import { useWorkspace } from "./context";
import { workspaceCopy } from "./copy";
import { useWorkspaceUpdate } from "./use-update";

/** Whether Aidash writes notes by itself. It stands beside those notes. */
export const DreamingToggle = () => {
  const copy = useCopy(workspaceCopy);
  const { workspace, administers } = useWorkspace();
  const update = useWorkspaceUpdate(workspace);
  return (
    <div className="grid gap-1 rounded-md border border-border px-3 py-2.5">
      <Check
        checked={workspace.dreaming_enabled}
        disabled={!administers || update.isPending}
        onChange={(event) =>
          update.mutate({ dreaming_enabled: event.target.checked })
        }
      >
        {copy.dreamingOn}
      </Check>
      <Hint className="pl-[22px]">
        <Sentences
          of={[
            copy.dreamingBody,
            workspace.tenant_kind === "personal"
              ? copy.dreamingPersonal
              : copy.dreamingShared,
          ]}
        />
      </Hint>
      {!administers && (
        <Hint className="pl-[22px]">{copy.dreamingAdminsOnly}</Hint>
      )}
      {update.isError && (
        <p role="alert" className="pl-[22px] text-xs text-destructive">
          {update.error.message}
        </p>
      )}
    </div>
  );
};
