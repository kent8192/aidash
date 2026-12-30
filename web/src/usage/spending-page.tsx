import { useQuery } from "@tanstack/react-query";
import { useNavigate, useSearch } from "@tanstack/react-router";
import { UsagePanel } from "@slots/usage";
import { useState } from "react";
import { queries } from "../api/queries";
import type { Workspace } from "../api/types";
import { CreditsField } from "../components/credits-field";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import {
  EmptyState,
  Hint,
  inlineFormClass,
  MainColumn,
  RowList,
  ScreenHeader,
  Section,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { creditsInput, formatMonth, parseCredits } from "../format";
import { shellCopy } from "../shell/copy";
import { useTenant } from "../tenants/context";
import { tenantCopy } from "../tenants/copy";
import {
  hasOtherPlaces,
  isAboveParent,
  isOnePlace,
  tenantAllowance,
} from "../tenants/model";
import { useTenantUpdate } from "../tenants/use-update";
import { Field, useCopy, useI18n } from "../ui";
import { WorkspaceProvider } from "../workspaces/context";
import { orderWorkspaces } from "../workspaces/model";
import { useWorkspaceUpdate } from "../workspaces/use-update";
import { AllowanceView } from "./allowance";
import { WorkspaceUsage } from "./workspace-usage";

/**
 * What the Tenant and its Workspaces spend, and the limits on it. A Member of
 * a Shared Tenant sees only the Workspaces that they work in.
 */
export function SpendingPage() {
  const copy = useCopy(tenantCopy);
  const shell = useCopy(shellCopy);
  const { locale } = useI18n();
  const { tenant, tenants, workspaces, administers } = useTenant();
  const detail = useQuery({
    ...queries.tenant(tenant.id),
    enabled: administers,
  });
  const limited = workspaces.some(
    ({ monthly_budget_nanocredits }) => monthly_budget_nanocredits !== null,
  );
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
                  <AllowanceView
                    allowance={tenantAllowance(usage_summary)}
                    judged={false}
                  />
                )}
              </Loaded>
            </Section>
            <TenantBudgetSection key={tenant.monthly_budget_nanocredits} />
            {(limited || !isOnePlace(tenant.kind, workspaces)) && (
              <WorkspaceBudgetsSection />
            )}
            <UsagePanel />
          </>
        )}
        <WorkspaceSection />
      </MainColumn>
    </>
  );
}

/** One Workspace at a time: its Tasks and each call that they made. */
function WorkspaceSection() {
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
}

function TenantBudgetSection() {
  const copy = useCopy(tenantCopy);
  const { tenant, workspaces } = useTenant();
  const update = useTenantUpdate(tenant);
  const alone = isOnePlace(tenant.kind, workspaces);
  return (
    <Section
      title={alone ? copy.ownBudget : copy.budget}
      description={alone ? copy.ownBudgetBody : copy.budgetBody}
    >
      <form
        className="grid gap-3"
        onSubmit={onSubmit((form) =>
          update.mutate({
            monthly_budget_nanocredits: parseCredits(
              String(form.get("budget")),
            ),
          }),
        )}
      >
        <CreditsField
          name="budget"
          label={copy.credits}
          hint={copy.creditsHint}
          initial={tenant.monthly_budget_nanocredits}
        />
        <FormFooter
          label={copy.budgetSave}
          pending={update.isPending}
          error={update.error}
        />
      </form>
    </Section>
  );
}

function WorkspaceBudgetsSection() {
  const copy = useCopy(tenantCopy);
  const { workspaces } = useTenant();
  return (
    <Section
      title={copy.workspaceBudgets}
      description={copy.workspaceBudgetsBody}
    >
      <RowList>
        {orderWorkspaces(workspaces).map((workspace) => (
          <WorkspaceBudget
            key={`${workspace.id}:${workspace.monthly_budget_nanocredits}`}
            workspace={workspace}
          />
        ))}
      </RowList>
    </Section>
  );
}

function WorkspaceBudget({ workspace }: { workspace: Workspace }) {
  const copy = useCopy(tenantCopy);
  const { tenant } = useTenant();
  const update = useWorkspaceUpdate(workspace);
  const saved = workspace.monthly_budget_nanocredits;
  const [value, setValue] = useState(creditsInput(saved));
  const limit = parseCredits(value);
  return (
    <div className="grid gap-1.5 py-2.5">
      <form
        className={inlineFormClass}
        onSubmit={onSubmit(() =>
          update.mutate({ monthly_budget_nanocredits: limit }),
        )}
      >
        <Field label={copy.limitOf(workspace.label)} className="flex-1">
          <Input
            type="number"
            inputMode="decimal"
            min={0.01}
            step="any"
            placeholder={copy.noLimit}
            value={value}
            onChange={(event) => setValue(event.target.value)}
          />
        </Field>
        <Button
          type="submit"
          variant="outline"
          aria-label={copy.saveLimit(workspace.label)}
          disabled={update.isPending || limit === saved}
        >
          {copy.save}
        </Button>
      </form>
      {isAboveParent(limit, tenant.monthly_budget_nanocredits) && (
        <Hint role="status">{copy.aboveTenant}</Hint>
      )}
      {update.isError && (
        <p role="alert" className="text-xs text-destructive">
          {update.error.message}
        </p>
      )}
    </div>
  );
}
