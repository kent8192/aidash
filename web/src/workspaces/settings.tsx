import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { UserPlus } from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { Member } from "../api/types";
import {
  ConfirmDialog,
  FormFooter,
  Loaded,
  onSubmit,
} from "../components/form";
import { Check, Notice, RowList, Section } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { formatDate } from "../format";
import { memberName } from "../people";
import { useTenant } from "../tenants/context";
import { Field, useCopy, useI18n } from "../ui";
import { AccessField } from "./access-field";
import { AddMemberDialog } from "./add-member-dialog";
import { useWorkspace } from "./context";
import { workspaceCopy } from "./copy";
import { DeleteWorkspaceDialog } from "./delete-dialog";
import { awaitsJoin, historyDisclosure, mayDelete, picksPeople } from "./model";
import { NetworkForm } from "./network-form";
import { useWorkspaceExit } from "./use-exit";
import { useWorkspaceUpdate } from "./use-update";

/** Everything that can be set for one Workspace, as far as this person may. */
export const WorkspaceSettings = () => {
  const { workspaces } = useTenant();
  const { workspace, administers } = useWorkspace();
  return (
    <>
      {administers && <NameForm key={workspace.label} />}
      {administers && <NetworkForm key={JSON.stringify(workspace.network)} />}
      {administers && workspace.tenant_kind === "shared" && (
        <AccessForm key={workspace.access_mode} />
      )}
      {picksPeople(workspace) && <PeopleSection />}
      {mayDelete(workspace, workspaces) && <DeleteSection />}
    </>
  );
};

export const NameForm = () => {
  const copy = useCopy(workspaceCopy);
  const { workspace } = useWorkspace();
  const update = useWorkspaceUpdate(workspace);
  const [label, setLabel] = useState(workspace.label);
  return (
    <form
      className="grid gap-3"
      onSubmit={onSubmit(() => update.mutate({ label: label.trim() }))}
    >
      <Field label={copy.nameOfWorkspace}>
        <Input
          required
          maxLength={80}
          value={label}
          onChange={(event) => setLabel(event.target.value)}
        />
      </Field>
      <FormFooter
        label={copy.save}
        pending={update.isPending}
        disabled={!label.trim() || label.trim() === workspace.label}
        error={update.error}
      />
    </form>
  );
};

/** Says what a change of access does before it is saved. */
const AccessForm = () => {
  const copy = useCopy(workspaceCopy);
  const { workspace } = useWorkspace();
  const update = useWorkspaceUpdate(workspace);
  const [access, setAccess] = useState(workspace.access_mode);
  const [accepted, setAccepted] = useState(false);
  const changed = access !== workspace.access_mode;
  const locked = awaitsJoin(workspace);
  const opens = changed && access === "open";
  const disclosure = historyDisclosure(accepted);
  return (
    <form
      className="grid gap-3"
      onSubmit={onSubmit(() =>
        update.mutate({ access_mode: access, ...(opens && disclosure) }),
      )}
    >
      <AccessField value={access} disabled={locked} onChange={setAccess} />
      {locked && <Notice>{copy.accessNeedsJoin}</Notice>}
      {changed && (
        <>
          <Notice tone="warning">
            {opens ? (
              <Check
                required
                checked={accepted}
                onChange={(event) => setAccepted(event.target.checked)}
              >
                {copy.accessWidens}
              </Check>
            ) : (
              copy.accessNarrows
            )}
          </Notice>
          <FormFooter
            label={copy.accessSave}
            pending={update.isPending}
            disabled={opens && !disclosure}
            error={update.error}
          />
        </>
      )}
    </form>
  );
};

const PeopleSection = () => {
  const copy = useCopy(workspaceCopy);
  const { locale } = useI18n();
  const { workspace, identity, administers } = useWorkspace();
  const client = useQueryClient();
  const members = useQuery(queries.members(workspace.id));
  const [adding, setAdding] = useState(false);
  const [removing, setRemoving] = useState<Member>();
  const exit = useWorkspaceExit();
  const isYou = (member: Member) => member.identity_id === identity;
  const remove = useMutation({
    mutationFn: (member: Member) =>
      api.members.remove(workspace.id, member.identity_id),
    onSuccess: async (_, member) => {
      // An administrator still sees that it exists; for a Member it is gone.
      if (isYou(member) && !administers) return exit(workspace.id);
      setRemoving(undefined);
      await Promise.all([
        client.invalidateQueries(queries.members(workspace.id)),
        isYou(member) && client.invalidateQueries(queries.workspaces()),
      ]);
    },
  });
  return (
    <Section
      level={4}
      title={copy.people}
      description={copy.peopleRestricted}
      action={
        administers && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={!members.data}
            onClick={() => setAdding(true)}
          >
            <UserPlus aria-hidden />
            {copy.add}
          </Button>
        )
      }
    >
      <Loaded query={members}>
        {(people) => (
          <RowList>
            {people.map((member) => (
              <div
                key={member.identity_id}
                className="flex min-h-11 items-center gap-3 px-1 py-1.5"
              >
                <span className="min-w-0 flex-1">
                  <span className="block truncate text-[13px] font-medium">
                    {memberName(member)}
                    {isYou(member) && (
                      <span className="font-normal text-faint">
                        {" "}
                        ({copy.you})
                      </span>
                    )}
                  </span>
                  <span className="block truncate text-[11px] text-faint">
                    {copy.joined} {formatDate(member.joined_at, locale)}
                  </span>
                </span>
                {(administers || isYou(member)) && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    aria-label={
                      isYou(member)
                        ? copy.leaveTitle(workspace.label)
                        : copy.removeTitle(memberName(member))
                    }
                    onClick={() => setRemoving(member)}
                  >
                    {isYou(member) ? copy.leave : copy.remove}
                  </Button>
                )}
              </div>
            ))}
          </RowList>
        )}
      </Loaded>
      {adding && members.data && (
        <AddMemberDialog
          members={members.data}
          close={() => setAdding(false)}
        />
      )}
      {removing && (
        <ConfirmDialog
          title={
            isYou(removing)
              ? copy.leaveTitle(workspace.label)
              : copy.removeTitle(memberName(removing))
          }
          label={isYou(removing) ? copy.leaveAction : copy.removeAction}
          pending={remove.isPending}
          error={remove.error}
          confirm={() => remove.mutate(removing)}
          close={() => {
            remove.reset();
            setRemoving(undefined);
          }}
        >
          <p>{isYou(removing) ? copy.leaveBody : copy.removeBody}</p>
        </ConfirmDialog>
      )}
    </Section>
  );
};

const DeleteSection = () => {
  const copy = useCopy(workspaceCopy);
  const { workspace } = useWorkspace();
  const [confirming, setConfirming] = useState(false);
  return (
    <Section level={4} title={copy.delete} description={copy.deleteBody}>
      <Button
        type="button"
        variant="destructive"
        size="sm"
        className="justify-self-start"
        onClick={() => setConfirming(true)}
      >
        {copy.delete}
      </Button>
      {confirming && (
        <DeleteWorkspaceDialog
          workspace={workspace}
          close={() => setConfirming(false)}
        />
      )}
    </Section>
  );
};
