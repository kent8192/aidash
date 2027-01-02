import { useState } from "react";
import type { ConnectionScope } from "../api/types";
import { Choice } from "../components/choice";
import { Check, Group, Hint } from "../components/patterns";
import { useTenant } from "../tenants/context";
import { isOnePlace } from "../tenants/model";
import { localized, useCopy } from "../ui";
import { orderWorkspaces } from "../workspaces/model";

const text = localized(
  {
    legend: "Workspace access scope",
    all: "All Workspaces",
    allBody: "Includes any Workspaces created in the future.",
    selected: "Selected Workspaces only",
    selectedBody: "Hidden from and inaccessible to Runs in other Workspaces.",
    choose: "Select at least one Workspace.",
  },
  {
    legend: "利用を許可するワークスペース",
    all: "全ワークスペース",
    allBody: "今後新しく作成されるワークスペースにも適用されます。",
    selected: "指定したワークスペースのみ",
    selectedBody: "対象外のワークスペースの Run からは参照・利用できません。",
    choose: "ワークスペースを 1 つ以上選択してください。",
  },
);

/** Which Workspaces a Connection serves. `scopeOf` reads the answer. */
export const ScopeField = ({ initial }: { initial?: ConnectionScope }) => {
  const copy = useCopy(text);
  const { tenant, workspaces } = useTenant();
  const [kind, setKind] = useState(initial?.kind ?? "all");
  const [chosen, setChosen] = useState<readonly string[]>(
    initial?.kind === "selected" ? initial.workspace_ids : [],
  );
  if (initial?.kind !== "selected" && isOnePlace(tenant.kind, workspaces))
    return null;
  return (
    <Group legend={copy.legend}>
      <div className="grid gap-2 sm:grid-cols-2">
        <Choice
          name="scope"
          value="all"
          chosen={kind}
          title={copy.all}
          onChoose={setKind}
        >
          {copy.allBody}
        </Choice>
        <Choice
          name="scope"
          value="selected"
          chosen={kind}
          title={copy.selected}
          onChoose={setKind}
        >
          {copy.selectedBody}
        </Choice>
      </div>
      {kind === "selected" && (
        <div className="grid gap-2 border-l-2 border-border pl-3">
          {orderWorkspaces(workspaces).map(({ id, label }) => (
            <Check
              key={id}
              name="workspace"
              value={id}
              checked={chosen.includes(id)}
              // The browser asks for a choice as long as there is none.
              required={chosen.length === 0}
              onChange={(event) =>
                setChosen((known) =>
                  event.target.checked
                    ? [...known, id]
                    : known.filter((entry) => entry !== id),
                )
              }
            >
              {label}
            </Check>
          ))}
          {chosen.length === 0 && <Hint role="status">{copy.choose}</Hint>}
        </div>
      )}
    </Group>
  );
};
