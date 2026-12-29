import { Button } from "./components/ui/button";
import { useI18n } from "./ui";
import { DataProtectionSettings } from "./data-protection";
import { StandingInstructionsSettings } from "./standing-instructions";
import { CacheDiagnostics } from "./cache-diagnostics";
import { BudgetSettings } from "./budgets";
import { OrgChartPanel } from "./org-chart";
import { TenantEmbeddingSettings } from "./tenant-embedding-settings";
import { ExecutionSettings } from "./execution-settings";
import { Connections } from "./connections/settings";
import { SiteSigninAdministration } from "./site-signins";
import { OAuthClients } from "./connections/clients";
import { ScopeCeilings } from "./connections/ceilings";
import { TenantSecrets } from "./tenant-secrets";
import type { ReactNode } from "react";
import { TenantPolicyAdministration } from "./authorization";
import { TenantIdentityAdministration } from "./dashboard-identity";
import { OwnCredentials } from "./subject-credentials";
import { LeaveTenantButton } from "./tenant-deletion";
import { useTenantAdministration } from "./tenant-administration";

/** Tenant settings and the Subject Credentials a person manages through their Mapping. */
export function TenantAccess({
  tenant,
  subject,
  fallback,
  configure,
}: {
  tenant: string;
  subject: string | null;
  fallback: ReactNode;
  configure?: () => void;
}) {
  const { locale } = useI18n();
  const overview = useTenantAdministration(tenant);
  const actions = overview.isError ? [] : (overview.data?.actions ?? []);
  const can = (action: string) => actions.includes(action);
  return (
    <>
      {configure &&
        !overview.isError &&
        overview.data?.can_start_configurator === true && (
          <Button onClick={configure}>
            {locale === "ja-JP"
              ? "エージェントに設定を頼む"
              : "Ask an agent to configure this Tenant"}
          </Button>
        )}
      {subject && overview.data && (
        <OwnCredentials
          key={`own-credentials-${tenant}`}
          tenant={tenant}
          subject={subject}
          canIssue={can("credential.create")}
        />
      )}
      <StandingInstructionsSettings
        key={`instructions-${tenant}`}
        tenant={tenant}
        canUpdate={can("tenant.instructions.update")}
      />
      <BudgetSettings
        key={`budgets-${tenant}`}
        tenant={tenant}
        subject={subject}
        modelCallUsage={
          overview.isError ? undefined : overview.data?.model_call_usage
        }
      />
      {!overview.isError && overview.data?.model_call_usage != null && (
        <CacheDiagnostics key={`cache-${tenant}`} tenant={tenant} />
      )}
      <OrgChartPanel key={`org-chart-${tenant}`} tenant={tenant} />
      <ExecutionSettings
        key={`execution-${tenant}`}
        tenant={tenant}
        canUpdate={can("tenant.update")}
      />
      {can("tenant.update") && (
        <TenantEmbeddingSettings key={`embedding-${tenant}`} tenant={tenant} />
      )}
      {can("policy.read") && (
        <DataProtectionSettings
          key={`data-protection-${tenant}`}
          tenant={tenant}
          canUpdate={can("policy.update")}
        />
      )}
      <TenantIdentityAdministration
        key={`identity-${tenant}`}
        tenant={tenant}
        // A member without administration actions still leaves from here.
        fallback={subject ? <LeaveTenantButton tenant={tenant} /> : fallback}
      />
      {(can("secret.manage") || can("secret.use")) && (
        <TenantSecrets
          key={`secrets-${tenant}`}
          tenant={tenant}
          canManage={can("secret.manage")}
          canUse={can("secret.use")}
        />
      )}
      {subject && overview.data && (
        <Connections
          key={`connections:${tenant}`}
          tenant={tenant}
          canAdminister={can("connection.administer")}
        />
      )}
      {subject && can("connection.administer") && (
        <SiteSigninAdministration
          key={`site-signins:${tenant}`}
          tenant={tenant}
        />
      )}
      {subject && (can("secret.use") || can("secret.manage")) && (
        <OAuthClients
          key={`clients:${tenant}`}
          tenant={tenant}
          canUse={can("secret.use")}
          canManage={can("secret.manage")}
        />
      )}
      {can("connection.scopes.update") && (
        <ScopeCeilings key={`ceilings:${tenant}`} tenant={tenant} />
      )}
      {([
        "policy.read",
        "credential.read",
        "credential.issue",
        "peer_mapping.read",
        "peer_mapping.update",
        "decision.read",
      ].some(can) ||
        !!overview.data?.issuable_subjects?.length) && (
        <TenantPolicyAdministration
          key={`policy-${tenant}`}
          tenant={tenant}
          can={can}
          issuableSubjects={overview.data?.issuable_subjects ?? []}
        />
      )}
    </>
  );
}
