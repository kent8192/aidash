import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { HistoryDisclosure } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { Check, Facts, formClass, Notice } from "../components/patterns";
import { formatCredits, formatDate } from "../format";
import { useCopy, useI18n } from "../ui";
import { useWorkspace } from "./context";
import { workspaceCopy } from "./copy";
import { historyDisclosure } from "./model";

/**
 * An administrator lets themselves into a Restricted Workspace. Until then it
 * shows only what the list of Workspaces says, and asks for nothing inside.
 */
export function JoinForm() {
  const copy = useCopy(workspaceCopy);
  const { locale } = useI18n();
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const [accepted, setAccepted] = useState(false);
  const disclosure = historyDisclosure(accepted);
  const join = useMutation({
    mutationFn: (body: HistoryDisclosure) =>
      api.workspaces.join(workspace.id, body),
    onSuccess: (joined) => {
      // The Workspace opens as soon as the list says that they are in it.
      client.setQueryData(queries.workspaces().queryKey, (known) =>
        known?.map((entry) => (entry.id === joined.id ? joined : entry)),
      );
    },
  });
  const limit = workspace.monthly_budget_nanocredits;
  return (
    <form
      className={formClass}
      onSubmit={onSubmit(() => {
        if (disclosure) join.mutate(disclosure);
      })}
    >
      <p className="max-w-[72ch] text-[13px] leading-relaxed text-muted-foreground">
        {copy.joinBody}
      </p>
      <Facts
        items={[
          [copy.joinCreated, formatDate(workspace.created_at, locale)],
          [
            copy.joinBudget,
            limit === null
              ? copy.joinNoBudget
              : copy.credits(formatCredits(limit, locale)),
            true,
          ],
        ]}
      />
      <Notice tone="warning">
        <Check
          required
          checked={accepted}
          onChange={(event) => setAccepted(event.target.checked)}
        >
          {copy.joinDisclosure}
        </Check>
      </Notice>
      <FormFooter
        label={copy.joinAction}
        pending={join.isPending}
        disabled={!disclosure}
        error={join.error}
      />
    </form>
  );
}
