import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useNavigate } from "@tanstack/react-router";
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
import {
  Check,
  Hint,
  inlineFormClass,
  MainColumn,
  Notice,
  RowList,
  ScreenHeader,
  Section,
  StateBadge,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { formatDate } from "../format";
import { memberName } from "../people";
import { Field, useCopy, useI18n } from "../ui";
import { useWorkspace } from "./context";
import { workspaceCopy } from "./copy";
import { InviteDialog } from "./invite-dialog";
import { managesPeople, startingWorkspace } from "./model";
import { useWorkspaceUpdate } from "./use-update";

export function WorkspaceSettingsPage() {
  const copy = useCopy(workspaceCopy);
  const { workspace, identity, owner } = useWorkspace();
  const people = managesPeople(workspace, identity);
  return (
    <>
      <ScreenHeader
        title={copy.title}
        meta={workspace.slug}
        status={
          <StateBadge tone="neutral">
            {workspace.kind === "personal"
              ? copy.personalKind
              : copy.sharedKind}
          </StateBadge>
        }
      />
      <MainColumn>
        {!owner && <Notice>{copy.ownerOnly}</Notice>}
        <GeneralSection key={workspace.label} />
        <DreamingSection />
        {workspace.kind === "shared" ? (
          <MembersSection />
        ) : (
          <Section title={copy.members} description={copy.membersPersonal}>
            {null}
          </Section>
        )}
        {people && <TransferSection />}
        {people && <DeleteSection />}
      </MainColumn>
    </>
  );
}

function GeneralSection() {
  const copy = useCopy(workspaceCopy);
  const { workspace, owner } = useWorkspace();
  const update = useWorkspaceUpdate(workspace);
  const [label, setLabel] = useState(workspace.label);
  return (
    <Section title={copy.general}>
      <form
        className="grid gap-3"
        onSubmit={onSubmit(() => update.mutate({ label: label.trim() }))}
      >
        <Field label={copy.name}>
          <Input
            required
            maxLength={80}
            value={label}
            disabled={!owner}
            onChange={(event) => setLabel(event.target.value)}
          />
        </Field>
        {owner && (
          <FormFooter
            label={copy.save}
            pending={update.isPending}
            disabled={!label.trim() || label.trim() === workspace.label}
            error={update.error}
          />
        )}
      </form>
    </Section>
  );
}

function DreamingSection() {
  const copy = useCopy(workspaceCopy);
  const { workspace, owner } = useWorkspace();
  const update = useWorkspaceUpdate(workspace);
  return (
    <Section title={copy.dreaming} description={copy.dreamingBody}>
      <div className="grid gap-2">
        <Check
          checked={workspace.dreaming_enabled}
          disabled={!owner || update.isPending}
          onChange={(event) =>
            update.mutate({ dreaming_enabled: event.target.checked })
          }
        >
          {copy.dreamingOn}
        </Check>
        <Hint className="pl-[22px]">
          {workspace.kind === "personal"
            ? copy.dreamingPersonal
            : copy.dreamingShared}
        </Hint>
        {update.isError && (
          <p role="alert" className="text-xs text-destructive">
            {update.error.message}
          </p>
        )}
      </div>
    </Section>
  );
}

function MembersSection() {
  const copy = useCopy(workspaceCopy);
  const { locale } = useI18n();
  const { workspace, identity, owner } = useWorkspace();
  const client = useQueryClient();
  const members = useQuery(queries.members(workspace.id));
  const [inviting, setInviting] = useState(false);
  const [removing, setRemoving] = useState<Member>();
  const remove = useMutation({
    mutationFn: (member: Member) =>
      api.members.remove(workspace.id, member.identity_id),
    onSuccess: async () => {
      setRemoving(undefined);
      await client.invalidateQueries(queries.members(workspace.id));
    },
  });
  return (
    <Section
      title={copy.members}
      description={copy.membersBody}
      action={
        owner && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => setInviting(true)}
          >
            <UserPlus aria-hidden />
            {copy.invite}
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
                    {member.identity_id === identity && (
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
                <StateBadge
                  tone={member.role === "owner" ? "brand" : "neutral"}
                >
                  {member.role === "owner" ? copy.owner : copy.member}
                </StateBadge>
                {owner && member.role !== "owner" && (
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    aria-label={copy.removeTitle(memberName(member))}
                    onClick={() => setRemoving(member)}
                  >
                    {copy.remove}
                  </Button>
                )}
              </div>
            ))}
          </RowList>
        )}
      </Loaded>
      {inviting && <InviteDialog close={() => setInviting(false)} />}
      {removing && (
        <ConfirmDialog
          title={copy.removeTitle(memberName(removing))}
          label={copy.removeAction}
          pending={remove.isPending}
          error={remove.error}
          confirm={() => remove.mutate(removing)}
          close={() => {
            remove.reset();
            setRemoving(undefined);
          }}
        >
          <p>{copy.removeBody}</p>
        </ConfirmDialog>
      )}
    </Section>
  );
}

function TransferSection() {
  const copy = useCopy(workspaceCopy);
  const { workspace, identity } = useWorkspace();
  const client = useQueryClient();
  const members = useQuery(queries.members(workspace.id));
  const [heir, setHeir] = useState("");
  const [confirming, setConfirming] = useState(false);
  const transfer = useMutation({
    mutationFn: () =>
      api.workspaces.transferOwnership(workspace.id, {
        new_owner_identity_id: heir,
      }),
    onSuccess: async () => {
      setConfirming(false);
      await Promise.all([
        client.invalidateQueries(queries.workspaces()),
        client.invalidateQueries(queries.members(workspace.id)),
      ]);
    },
  });
  const chosen = members.data?.find((member) => member.identity_id === heir);
  return (
    <Section title={copy.transfer} description={copy.transferBody}>
      <Loaded query={members}>
        {(all) => {
          const others = all.filter(
            (member) => member.identity_id !== identity,
          );
          if (others.length === 0) return <Hint>{copy.transferNobody}</Hint>;
          return (
            <form
              className={inlineFormClass}
              onSubmit={onSubmit(() => setConfirming(true))}
            >
              <Field label={copy.transferTo} className="flex-1">
                <NativeSelect
                  required
                  value={heir}
                  onChange={(event) => setHeir(event.target.value)}
                >
                  <option value="">{copy.transferChoose}</option>
                  {others.map((member) => (
                    <option key={member.identity_id} value={member.identity_id}>
                      {memberName(member)}
                    </option>
                  ))}
                </NativeSelect>
              </Field>
              <Button type="submit" variant="outline" disabled={!chosen}>
                {copy.transferAction}
              </Button>
            </form>
          );
        }}
      </Loaded>
      {confirming && chosen && (
        <ConfirmDialog
          title={copy.transferAction}
          label={copy.transferAction}
          pending={transfer.isPending}
          error={transfer.error}
          confirm={() => transfer.mutate()}
          close={() => setConfirming(false)}
        >
          <p className="font-medium text-foreground">{memberName(chosen)}</p>
          <p>{copy.transferBody}</p>
        </ConfirmDialog>
      )}
    </Section>
  );
}

function DeleteSection() {
  const copy = useCopy(workspaceCopy);
  const { workspace, workspaces } = useWorkspace();
  const client = useQueryClient();
  const navigate = useNavigate();
  const [confirming, setConfirming] = useState(false);
  const remove = useMutation({
    mutationFn: () => api.workspaces.remove(workspace.id),
    onSuccess: async () => {
      const left = workspaces.filter((entry) => entry.id !== workspace.id);
      const next = startingWorkspace(left, null);
      // Leave first: the address of a deleted Workspace opens nothing.
      if (next) await navigate({ to: "/w/$ws/tasks", params: { ws: next.id } });
      client.setQueryData(queries.workspaces().queryKey, left);
    },
  });
  return (
    <Section title={copy.delete} description={copy.deleteBody}>
      <Button
        type="button"
        variant="destructive"
        className="justify-self-start"
        onClick={() => setConfirming(true)}
      >
        {copy.delete}
      </Button>
      {confirming && (
        <ConfirmDialog
          title={copy.deleteTitle(workspace.label)}
          label={copy.deleteAction}
          typed={{ label: copy.deleteType, value: workspace.label }}
          pending={remove.isPending}
          error={remove.error}
          confirm={() => remove.mutate()}
          close={() => setConfirming(false)}
        >
          <p>{copy.deleteBody}</p>
        </ConfirmDialog>
      )}
    </Section>
  );
}
