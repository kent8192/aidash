import type { WorkspaceAccess } from "../api/types";
import { Choice } from "../components/choice";
import { Group } from "../components/patterns";
import { useCopy } from "../ui";
import { workspaceCopy } from "./copy";

const modes = ["open", "restricted"] as const satisfies WorkspaceAccess[];

/** Who can open a Workspace of a Shared Tenant, with what that means. */
export const AccessField = ({
  value,
  disabled = false,
  onChange,
}: {
  value: WorkspaceAccess;
  disabled?: boolean;
  onChange: (value: WorkspaceAccess) => void;
}) => {
  const copy = useCopy(workspaceCopy);
  const meaning = { open: copy.openBody, restricted: copy.restrictedBody };
  return (
    <Group legend={copy.access} disabled={disabled}>
      <div className="grid gap-2 sm:grid-cols-2">
        {modes.map((mode) => (
          <Choice
            key={mode}
            name="access_mode"
            value={mode}
            chosen={value}
            onChoose={onChange}
            title={copy[mode]}
          >
            {meaning[mode]}
          </Choice>
        ))}
      </div>
    </Group>
  );
};
