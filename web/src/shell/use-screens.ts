import { useTenant } from "../tenants/context";
import { hasOtherPlaces } from "../tenants/model";
import { useCopy } from "../ui";
import { shellCopy } from "./copy";
import {
  inboxScreen,
  tenantScreens,
  workScreens,
  type Screen,
} from "./screens";

/** The screens in the order that the rail and the number keys have. */
export const useScreens = () => {
  const copy = useCopy(shellCopy);
  const { tenant, tenants, workspace, workspaces } = useTenant();
  const several = hasOtherPlaces(tenants, workspaces);
  const groups: { name: string | null; screens: readonly Screen[] }[] = [
    { name: null, screens: inboxScreen },
  ];
  if (workspace)
    groups.push({
      name: several ? workspace.label : copy.workGroup,
      screens: workScreens(workspace.id),
    });
  groups.push({
    name: several ? tenant.label : copy.setupGroup,
    screens: tenantScreens(tenant.id),
  });
  return { groups, screens: groups.flatMap(({ screens }) => screens), several };
};
