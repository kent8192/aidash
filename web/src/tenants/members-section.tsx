import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { UserPlus } from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { TenantMember, TenantRole } from "../api/types";
import { ConfirmDialog, Loaded } from "../components/form";
import { Hint, RowList, Section, StateBadge } from "../components/patterns";
import { Button } from "../components/ui/button";
import { NativeSelect } from "../components/ui/native-select";
import { formatDate } from "../format";
import { memberName } from "../people";
import { useCopy, useI18n } from "../ui";
import { useTenant } from "./context";
import { tenantCopy } from "./copy";
import { InviteDialog } from "./invite-dialog";
import { assignsRoles, isLastOwner, managesPeople, mayRemove } from "./model";
import { useTenantExit } from "./use-exit";

/** Who works in a Shared Tenant. A Personal one has nobody to list. */
export const MembersSection = () => {
  const copy = useCopy(tenantCopy);
  const { tenant } = useTenant();
  const members = useQuery(queries.tenantMembers(tenant.id));
  const [inviting, setInviting] = useState(false);
  const [removing, setRemoving] = useState<TenantMember>();
  return (
    <Section
      title={copy.membersTitle}
      description={copy.membersBody}
      action={
        managesPeople(tenant) && (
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
              <MemberRow
                key={member.identity_id}
                member={member}
                people={people}
                remove={() => setRemoving(member)}
              />
            ))}
          </RowList>
        )}
      </Loaded>
      <Hint>{copy.rolesHelp}</Hint>
      {inviting && <InviteDialog close={() => setInviting(false)} />}
      {removing && (
        <RemoveDialog member={removing} close={() => setRemoving(undefined)} />
      )}
    </Section>
  );
};

const roles = ["owner", "admin", "member"] as const satisfies TenantRole[];
const roleTone = { owner: "brand", admin: "brand", member: "neutral" } as const;

const MemberRow = ({
  member,
  people,
  remove,
}: {
  member: TenantMember;
  people: TenantMember[];
  remove: () => void;
}) => {
  const copy = useCopy(tenantCopy);
  const { locale } = useI18n();
  const { tenant, identity } = useTenant();
  const client = useQueryClient();
  const setRole = useMutation({
    mutationFn: (role: TenantRole) =>
      api.tenantMembers.setRole(tenant.id, member.identity_id, { role }),
    onSuccess: () =>
      Promise.all([
        client.invalidateQueries(queries.tenantMembers(tenant.id)),
        // An Owner who steps down has less to do here from now on.
        client.invalidateQueries(queries.tenants()),
        client.invalidateQueries(queries.workspaces()),
      ]),
  });
  const name = memberName(member);
  const you = member.identity_id === identity;
  const last = isLastOwner(member, people);
  return (
    <div className="grid gap-1 px-1 py-1.5">
      <div className="flex min-h-9 min-w-0 flex-wrap items-center gap-x-3 gap-y-1">
        <span className="min-w-0 flex-1 basis-40">
          <span className="block truncate text-[13px] font-medium">
            {name}
            {you && (
              <span className="font-normal text-faint"> ({copy.you})</span>
            )}
          </span>
          <span className="block truncate text-[11px] text-faint">
            {copy.joined} {formatDate(member.joined_at, locale)}
          </span>
        </span>
        {assignsRoles(tenant) ? (
          <NativeSelect
            aria-label={copy.roleOf(name)}
            wrapperClassName="w-36"
            value={setRole.variables ?? member.role}
            disabled={last || setRole.isPending}
            title={last ? copy.lastOwner : undefined}
            onChange={(event) => {
              const role = roles.find((entry) => entry === event.target.value);
              if (role) setRole.mutate(role, { onSettled: setRole.reset });
            }}
          >
            {roles.map((role) => (
              <option key={role} value={role}>
                {copy.roles[role]}
              </option>
            ))}
          </NativeSelect>
        ) : (
          <StateBadge tone={roleTone[member.role]}>
            {copy.roles[member.role]}
          </StateBadge>
        )}
        {mayRemove(tenant, member, people, identity) && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            aria-label={
              you ? copy.leaveTitle(tenant.label) : copy.removeTitle(name)
            }
            onClick={remove}
          >
            {you ? copy.leave : copy.remove}
          </Button>
        )}
      </div>
      {setRole.isError && (
        <p role="alert" className="text-xs text-destructive">
          {setRole.error.message}
        </p>
      )}
      {last && assignsRoles(tenant) && people.length > 1 && (
        <Hint>{copy.lastOwner}</Hint>
      )}
    </div>
  );
};

const RemoveDialog = ({
  member,
  close,
}: {
  member: TenantMember;
  close: () => void;
}) => {
  const copy = useCopy(tenantCopy);
  const client = useQueryClient();
  const { tenant, identity } = useTenant();
  const exit = useTenantExit();
  const you = member.identity_id === identity;
  const remove = useMutation({
    mutationFn: () => api.tenantMembers.remove(tenant.id, member.identity_id),
    onSuccess: async () => {
      if (you) return exit(tenant.id);
      close();
      await client.invalidateQueries({
        predicate: ({ queryKey }) => queryKey.includes("members"),
      });
    },
  });
  return (
    <ConfirmDialog
      title={
        you
          ? copy.leaveTitle(tenant.label)
          : copy.removeTitle(memberName(member))
      }
      label={you ? copy.leaveAction : copy.removeAction}
      pending={remove.isPending}
      error={remove.error}
      confirm={() => remove.mutate()}
      close={close}
    >
      <p>{you ? copy.leaveBody : copy.removeBody}</p>
    </ConfirmDialog>
  );
};
