import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate, useParams } from "@tanstack/react-router";
import { useState } from "react";
import { api } from "../api/client";
import { messageOf, statusOf } from "../api/errors";
import { queries } from "../api/queries";
import type { HistoryDisclosure, InvitationPreview } from "../api/types";
import { Loaded, onSubmit } from "../components/form";
import {
  Alert,
  Check,
  Facts,
  Hint,
  Notice,
  Sentences,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime } from "../format";
import { AuthCard } from "../shell/auth-card";
import { shellCopy } from "../shell/copy";
import { NoticePage } from "../shell/notice-page";
import { useCopy, useI18n } from "../ui";
import { historyDisclosure } from "../workspaces/model";
import { tenantCopy } from "./copy";

/** 404 for a link that nobody issued, 409 for one that was used or expired. */
const isGone = (error: unknown) => [404, 409].includes(statusOf(error) ?? 0);

/** An invited person sees who asks them where before they join anything. */
export const InvitationPage = () => {
  const copy = useCopy(tenantCopy);
  const shell = useCopy(shellCopy);
  const { token } = useParams({ from: "/arriving/invitations/$token" });
  const preview = useQuery(queries.invitation(token));
  if (isGone(preview.error))
    return (
      <NoticePage
        title={copy.acceptGoneTitle}
        body={copy.acceptGone}
        action={shell.home}
      />
    );
  return (
    <AuthCard
      title={
        preview.data
          ? copy.acceptTitle(preview.data.tenant_label)
          : copy.acceptOpening
      }
    >
      <Loaded query={preview}>
        {(invitation) => (
          <AcceptForm key={token} token={token} invitation={invitation} />
        )}
      </Loaded>
    </AuthCard>
  );
};

const AcceptForm = ({
  token,
  invitation: { inviter_name, role, workspace_labels, expires_at },
}: {
  token: string;
  invitation: InvitationPreview;
}) => {
  const copy = useCopy(tenantCopy);
  const { locale } = useI18n();
  const client = useQueryClient();
  const navigate = useNavigate();
  const [accepted, setAccepted] = useState(false);
  const disclosure = historyDisclosure(accepted);
  const accept = useMutation({
    mutationFn: (body: HistoryDisclosure) =>
      api.invitations.accept(token, body),
    onSuccess: async ({ workspace_id }) => {
      await Promise.all([
        client.invalidateQueries(queries.tenants()),
        client.invalidateQueries(queries.workspaces()),
      ]);
      await navigate({ to: "/w/$ws/tasks", params: { ws: workspace_id } });
    },
  });
  return (
    <form
      className="grid gap-4"
      onSubmit={onSubmit(() => {
        if (disclosure) accept.mutate(disclosure);
      })}
    >
      <p className="text-muted-foreground">
        <Sentences
          of={[
            ...(inviter_name ? [copy.acceptFrom(inviter_name)] : []),
            copy.acceptBody,
          ]}
        />
      </p>
      <Facts
        items={[
          [copy.acceptRole, copy.roles[role]],
          ...(workspace_labels.length > 0
            ? [[copy.acceptWorkspaces, workspace_labels.join(", ")] as const]
            : []),
          [copy.acceptUntil, formatDateTime(expires_at, locale)],
        ]}
      />
      <Notice tone="warning">
        <Check
          required
          checked={accepted}
          onChange={(event) => setAccepted(event.target.checked)}
        >
          {copy.acceptDisclosure}
        </Check>
      </Notice>
      <Hint>{copy.acceptPrivate}</Hint>
      {accept.isError && (
        <Alert>
          {isGone(accept.error) ? copy.acceptGone : messageOf(accept.error)}
        </Alert>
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
  );
};
