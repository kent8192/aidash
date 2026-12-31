import { useQuery } from "@tanstack/react-query";
import { useNavigate, useSearch } from "@tanstack/react-router";
import { UsagePanel } from "@slots/usage";
import { queries } from "../api/queries";
import { Loaded } from "../components/form";
import {
  EmptyState,
  MainColumn,
  ScreenHeader,
  Section,
} from "../components/patterns";
import { NativeSelect } from "../components/ui/native-select";
import { formatMonth } from "../format";
import { shellCopy } from "../shell/copy";
import { useTenant } from "../tenants/context";
import { tenantCopy } from "../tenants/copy";
import { hasOtherPlaces } from "../tenants/model";
import { Field, useCopy, useI18n } from "../ui";
import { WorkspaceProvider } from "../workspaces/context";
import { orderWorkspaces } from "../workspaces/model";
import { SpendingFacts } from "./spending-facts";
import { WorkspaceUsage } from "./workspace-usage";

/**
 * What the Tenant and its Workspaces spend. A Member of a Shared Tenant sees
 * only the Workspaces that they work in.
 */
export const SpendingPage = () => {
  const copy = useCopy(tenantCopy);
  const shell = useCopy(shellCopy);
  const { locale } = useI18n();
  const { tenant, tenants, workspaces, administers } = useTenant();
  const detail = useQuery({
    ...queries.tenant(tenant.id),
    enabled: administers,
  });
  return (
    <>
      <ScreenHeader
        title={shell.spending}
        section={hasOtherPlaces(tenants, workspaces) && tenant.label}
        meta={
          detail.data && formatMonth(detail.data.usage_summary.month, locale)
        }
      />
      <MainColumn>
        {administers && (
          <>
            <Section
              title={copy.month}
              description={copy.monthBody[tenant.kind]}
            >
              <Loaded query={detail}>
                {({ usage_summary }) => (
                  <SpendingFacts spending={usage_summary} />
                )}
              </Loaded>
            </Section>
            <UsagePanel />
          </>
        )}
        <WorkspaceSection />
      </MainColumn>
    </>
  );
};

/** One Workspace at a time: its Tasks and each call that they made. */
const WorkspaceSection = () => {
  const copy = useCopy(tenantCopy);
  const open = useTenant();
  const { workspace: named } = useSearch({
    from: "/signed-in/t/$tenant/spending",
  });
  const navigate = useNavigate({ from: "/t/$tenant/spending" });
  const joined = orderWorkspaces(open.workspaces).filter(
    ({ is_member }) => is_member,
  );
  const shown = joined.find(({ id }) => id === named) ?? open.workspace;
  if (!shown)
    return (
      <EmptyState title={copy.noWorkspaces}>{copy.noWorkspacesBody}</EmptyState>
    );
  return (
    <WorkspaceProvider key={shown.id} workspace={shown}>
      {joined.length > 1 && (
        <Field label={copy.spendingOf} className="border-t border-border pt-5">
          <NativeSelect
            wrapperClassName="max-w-sm"
            value={shown.id}
            onChange={(event) =>
              void navigate({
                search: (known) => ({
                  ...known,
                  workspace: event.target.value,
                }),
                replace: true,
              })
            }
          >
            {joined.map((workspace) => (
              <option key={workspace.id} value={workspace.id}>
                {workspace.label}
              </option>
            ))}
          </NativeSelect>
        </Field>
      )}
      <WorkspaceUsage />
    </WorkspaceProvider>
  );
};
