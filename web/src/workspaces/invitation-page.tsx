import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useNavigate, useParams } from "@tanstack/react-router";
import { useState } from "react";
import { api } from "../api/client";
import { messageOf, statusOf } from "../api/errors";
import { queries } from "../api/queries";
import type { HistoryDisclosure } from "../api/types";
import { onSubmit } from "../components/form";
import { Alert, Check, Hint, Notice } from "../components/patterns";
import { Button } from "../components/ui/button";
import { AuthCard } from "../shell/auth-card";
import { useCopy } from "../ui";
import { workspaceCopy } from "./copy";
import { historyDisclosure } from "./model";

/** An invited person joins only after confirming the same disclosure. */
export function InvitationPage() {
  const copy = useCopy(workspaceCopy);
  const { token } = useParams({ from: "/signed-in/invitations/$token" });
  const client = useQueryClient();
  const navigate = useNavigate();
  const [accepted, setAccepted] = useState(false);
  const disclosure = historyDisclosure(accepted);
  const accept = useMutation({
    mutationFn: (body: HistoryDisclosure) => api.members.accept(token, body),
    onSuccess: async (workspace) => {
      await client.invalidateQueries(queries.workspaces());
      await navigate({ to: "/w/$ws/tasks", params: { ws: workspace.id } });
    },
  });
  // 404 for a link nobody issued to this person, 409 for one that was used.
  const gone = [404, 409].includes(statusOf(accept.error) ?? 0);
  return (
    <AuthCard title={copy.inviteTitleAccept}>
      <form
        className="grid gap-4"
        onSubmit={onSubmit(() => {
          if (disclosure) accept.mutate(disclosure);
        })}
      >
        <p className="text-muted-foreground">{copy.acceptBody}</p>
        <Notice tone="warning">
          <Check
            required
            checked={accepted}
            onChange={(event) => setAccepted(event.target.checked)}
          >
            {copy.acceptDisclosure}
          </Check>
        </Notice>
        <Hint>{copy.acceptPlan}</Hint>
        {accept.isError && (
          <Alert>{gone ? copy.acceptGone : messageOf(accept.error)}</Alert>
        )}
        <div className="flex flex-wrap justify-end gap-2">
          <Button
            type="button"
            variant="ghost"
            onClick={() => void navigate({ to: "/" })}
          >
            {copy.acceptLater}
          </Button>
          <Button type="submit" disabled={!disclosure || accept.isPending}>
            {copy.acceptAction}
          </Button>
        </div>
      </form>
    </AuthCard>
  );
}
