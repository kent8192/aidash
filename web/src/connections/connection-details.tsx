import { KeyRound } from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import type { Connection } from "../api/types";
import { Facts, Notice, type Fact } from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDate, nameIn } from "../format";
import { Actions, EditButton, RemoveButton } from "../registry/actions";
import { useTenant } from "../tenants/context";
import { isOnePlace } from "../tenants/model";
import { useCopy, useI18n } from "../ui";
import { ConnectionDialog } from "./connection-dialog";
import { connectionCopy } from "./copy";
import { SecretDialog } from "./secret-form";

/** What one Connection may do, and the hand-over of its credential. */
export const ConnectionDetails = ({
  connection,
}: {
  connection: Connection;
}) => {
  const copy = useCopy(connectionCopy);
  const { locale } = useI18n();
  const { tenant, administers, workspaces } = useTenant();
  const [open, setOpen] = useState<"secret" | "edit">();
  const close = () => setOpen(undefined);
  const { name, account, state, workspace_scope: scope } = connection;
  const waits = state === "pending" || state === "needs_reconnection";
  const facts: Fact[] = [
    [copy.state, copy.states[state]],
    [copy.provider, connection.provider],
  ];
  if (account) facts.push([copy.account, account]);
  if (scope.kind === "selected" || !isOnePlace(tenant.kind, workspaces))
    facts.push([
      copy.workspaces,
      scope.kind === "all"
        ? copy.allWorkspaces
        : scope.workspace_ids
            .map((id) =>
              nameIn(workspaces, id, ({ label }) => label, copy.otherWorkspace),
            )
            .join(", "),
    ]);
  facts.push(
    [copy.hosts, connection.destinations.join(", "), true],
    [copy.operations, connection.operations.join(", "), true],
    [copy.added, formatDate(connection.created_at, locale)],
  );
  const secret = waits ? copy.enterSecret : copy.replaceSecret;
  return (
    <>
      {administers && waits && <Notice tone="warning">{copy.pending}</Notice>}
      <Facts items={facts} />
      {administers && (
        <Actions>
          {state !== "revoked" && (
            <>
              <Button
                type="button"
                size="sm"
                variant={waits ? "default" : "outline"}
                aria-label={copy.labelled(secret, name)}
                onClick={() => setOpen("secret")}
              >
                <KeyRound aria-hidden />
                {secret}
              </Button>
              <EditButton name={name} edit={() => setOpen("edit")} />
            </>
          )}
          <RemoveButton
            name={name}
            label={copy.removeAction}
            kinds={["connections", "models"]}
            remove={() => api.connections.remove(tenant.id, connection.id)}
          >
            <p>{copy.removeBody}</p>
          </RemoveButton>
        </Actions>
      )}
      {open === "secret" && (
        <SecretDialog connection={connection} close={close} />
      )}
      {open === "edit" && (
        <ConnectionDialog connection={connection} close={close} />
      )}
    </>
  );
};
