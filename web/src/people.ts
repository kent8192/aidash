import { useQuery } from "@tanstack/react-query";
import { queries } from "./api/queries";
import type { Member } from "./api/types";
import { useTenant } from "./tenants/context";
import { localized, useCopy } from "./ui";
import { useWorkspace } from "./workspaces/context";

const text = localized(
  { you: "You", former: "Removed member" },
  { you: "自分", former: "退出済みメンバー" },
);
export const memberName = (member: Member): string => {
  return member.display_name ?? member.email ?? member.identity_id;
};
const useNames = (members: Member[] | undefined, identity: string) => {
  const copy = useCopy(text);
  const find = (id: string) =>
    members?.find((member) => member.identity_id === id);
  return {
    isMember: (id: string) => id === identity || find(id) !== undefined,
    /** Someone who left has no name here any more. */
    nameOf(id: string): string {
      if (id === identity) return copy.you;
      const member = find(id);
      return member ? memberName(member) : members ? copy.former : "…";
    },
  };
};
/** The people of the open Workspace by id. */
export const usePeople = () => {
  const { workspace, identity } = useWorkspace();
  const members = useQuery(queries.members(workspace.id)).data;
  return useNames(members, identity);
};
/** The people of the open Tenant by id. */
export const useTenantPeople = () => {
  const { tenant, identity } = useTenant();
  const members = useQuery(queries.tenantMembers(tenant.id)).data;
  return useNames(members, identity);
};
