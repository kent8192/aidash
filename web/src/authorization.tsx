import { CompletionAttachmentLimits } from "./completion-attachment-limits";
import type { State } from "./types";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import { Textarea } from "./components/ui/textarea";
import { historyEntry } from "./authorization-history";
import { RecordView } from "./record-view";
import { useState } from "react";
import { ShieldCheck, ShieldX } from "lucide-react";
import { PeerMappings } from "./peer-mappings";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  authorizationSnapshot,
  authorizationReplace,
  authorizationSimulate,
  authorizationEvaluate,
  authorizationRevisions,
  authorizationDecisions,
  authorizationCredentials,
  authorizationIssueCredential,
  authorizationRevokeCredential,
  transactionRevocations,
} from "./generated/aidash";
import type {
  Credential,
  Decision,
  Evaluation,
  IssuedCredential,
  PolicyBundle,
  Snapshot,
} from "./generated/models";
import { ApiError, apiFetch } from "./transport";
import { useBusyRetry } from "./policy-busy";
import {
  Badge,
  credentialEndReason,
  Empty,
  Field,
  JsonView,
  Modal,
  Panel,
  useI18n,
  type StatusTone,
} from "./ui";
import {
  Alert,
  Check,
  Disclosure,
  Facts,
  HistoryRow,
  Hint,
  Loading,
  Metric,
  MetricRow,
  Notice,
  Pager,
  RowList,
} from "./components/patterns";
import { cn } from "./lib/utils";
import { CreateTenantForm, TenantInvitations } from "./tenancy";
import { DeleteTenantForm, DeploymentTenants } from "./tenant-deletion";

const PAGE_SIZE = 25;

const accessTones = {
  authAllowed: "success",
  authApproved: "success",
  authActive: "success",
  authDenied: "danger",
  authRevoked: "danger",
  authExpired: "warning",
  authExpiringSoon: "warning",
  authDisabled: "neutral",
} satisfies Record<string, StatusTone>;

/** The groups an Invitation or a Tenant Administrator may assign. */
function assignableGroups(bundle: PolicyBundle): string[] {
  return Object.entries(bundle.groups)
    .filter(([, group]) => group.assignable)
    .map(([name]) => name)
    .sort();
}

/** Access-control state badge; keeps the `badge <state>` hook class. */
function AccessBadge({ value }: { value: keyof typeof accessTones }) {
  return <Badge value={value} tone={accessTones[value]} />;
}
const object = (value: unknown): Record<string, unknown> =>
  value !== null && typeof value === "object" && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
const jsonObject = (text: string) => {
  const value: unknown = JSON.parse(text);
  if (value === null || typeof value !== "object" || Array.isArray(value))
    throw new Error("authJsonObject");
  return value as Record<string, unknown>;
};
const pretty = (value: unknown) => JSON.stringify(value, null, 2);

/** What the caller may do on a Tenant's policy page: everything for a
 *  Deployment Administrator, its Tenant's policy actions for a subject acting
 *  through a Mapping (#363). The server decides; hidden controls only spare a
 *  refused request. */
type PolicyAccess = {
  deploymentAdministrator: boolean;
  issuableSubjects?: string[];
  can: (action: string) => boolean;
};
// ADR 0102: the role keeps only whole-policy read and replacement. Credentials,
// Peer Mappings, simulation, revisions and decisions are Tenant authority.
const DEPLOYMENT_ADMINISTRATOR: PolicyAccess = {
  deploymentAdministrator: true,
  can: (action) => action === "policy.read" || action === "policy.update",
};

/** A Tenant's policy, credentials and Peer Mappings, each shown under the
 *  caller's independently granted action. */
export function TenantPolicyAdministration({
  tenant,
  can,
  issuableSubjects,
}: {
  tenant: string;
  can: (action: string) => boolean;
  issuableSubjects: string[];
}) {
  return (
    <div className="authorization-page grid min-w-0 gap-6">
      <TenantAuthorization
        tenant={tenant}
        invitations={false}
        access={{ deploymentAdministrator: false, can, issuableSubjects }}
      />
    </div>
  );
}

/** A Deployment Administrator's view of one Tenant at a time. */
export function AuthorizationPage({
  invitations,
  offering,
}: {
  /** Whether this Deployment issues Invitations. */
  invitations: boolean;
  offering?: State["offering"];
}) {
  const { t } = useI18n();
  const client = useQueryClient();
  const [tenant, setTenant] = useState("");
  return (
    <div className="authorization-page grid min-w-0 gap-6">
      <div className="grid min-w-0 gap-3">
        <Hint>{t("authorizationHelp")}</Hint>
        <div className="w-full max-w-sm">
          <CreateTenantForm onCreated={(created) => setTenant(created.name)} />
        </div>
        <DeploymentTenants offering={offering} />
        <form
          className="flex flex-wrap items-end gap-2"
          onSubmit={(event) => {
            event.preventDefault();
            setTenant(
              String(new FormData(event.currentTarget).get("tenant")).trim(),
            );
          }}
        >
          <div className="w-full min-w-0 sm:w-72">
            <Field label={t("tenant")}>
              <Input
                name="tenant"
                required
                maxLength={256}
                autoComplete="off"
                spellCheck={false}
                className="font-mono"
              />
            </Field>
          </div>
          <Button variant="outline">{t("open")}</Button>
        </form>
      </div>
      {tenant && (
        <TenantAuthorization
          key={tenant}
          tenant={tenant}
          invitations={invitations}
          onDeleted={() => {
            // The deleted Tenant's policy now answers 410; stop polling it and
            // show the list with its deletion.
            setTenant("");
            client.removeQueries({ queryKey: ["authorization", tenant] });
            void client.invalidateQueries({
              queryKey: ["deployment-tenants"],
            });
          }}
          access={DEPLOYMENT_ADMINISTRATOR}
        />
      )}
    </div>
  );
}

function TenantAuthorization({
  tenant,
  invitations,
  onDeleted,
  access,
}: {
  tenant: string;
  invitations: boolean;
  /** The Deployment Administrator deleted this Tenant. Only the Deployment
   *  Administrator's page passes it; members delete from their Tenant page. */
  onDeleted?: () => void;
  access: PolicyAccess;
}) {
  const { t, locale } = useI18n();
  const client = useQueryClient();
  const path = encodeURIComponent(tenant);
  const [editor, setEditor] = useState<Snapshot | null>(null);
  const [issuing, setIssuing] = useState(false);
  const [issued, setIssued] = useState<IssuedCredential | null>(null);
  const [issuedChoices, setIssuedChoices] = useState<Credential[]>([]);
  const [revoking, setRevoking] = useState<Credential | null>(null);
  const [error, setError] = useState("");
  // Warnings from the last saved policy; the policy is saved regardless (#1170).
  const [policyWarnings, setPolicyWarnings] = useState<
    { code: string; message: string }[]
  >([]);
  const busyRetry = useBusyRetry();
  const [busy, setBusy] = useState(false);
  const snapshot = useQuery({
    queryKey: ["authorization", tenant, "snapshot"],
    queryFn: () => authorizationSnapshot(path),
    enabled: access.can("policy.read"),
    retry: false,
    refetchInterval: 5000,
  });
  const missing =
    access.can("policy.read") &&
    snapshot.error instanceof ApiError &&
    snapshot.error.status === 404;
  const current =
    access.can("policy.read") && !snapshot.isError ? snapshot.data : undefined;
  const admissions = useQuery({
    queryKey: ["authorization", tenant, "transaction-revocations"],
    queryFn: () => transactionRevocations(path),
    enabled: access.deploymentAdministrator,
    refetchInterval: 1000,
  });
  const credentials = useQuery({
    queryKey: ["authorization", tenant, "credentials"],
    queryFn: async () => {
      const all: Credential[] = [];
      for (let offset = 0; ; offset += 200) {
        const page = await authorizationCredentials(path, { offset });
        all.push(...page);
        if (page.length < 200) return all;
      }
    },
    enabled: access.can("credential.read"),
    refetchInterval: 5000,
  });
  // A Deployment Administrator issues no Subject Credentials (ADR 0063/0102).
  const issueSubjects = access.deploymentAdministrator
    ? []
    : (access.issuableSubjects ?? []);
  const canIssue = issueSubjects.length > 0;
  const mappingCredentials = [
    ...new Map(
      [
        ...issuedChoices,
        ...(!credentials.isError && access.can("credential.read")
          ? (credentials.data ?? [])
          : []),
      ].map((credential) => [credential.id, credential]),
    ).values(),
  ];
  const message = (reason: unknown) =>
    reason instanceof ApiError && reason.status === 409
      ? t("authConflict")
      : reason instanceof Error
        ? t(reason.message)
        : String(reason);
  const mutate = async (
    action: () => Promise<unknown>,
    done?: () => void,
  ): Promise<boolean> => {
    if (busy) return false;
    setBusy(true);
    setError("");
    busyRetry.clear();
    try {
      await action();
      await client.invalidateQueries();
      done?.();
      return true;
    } catch (reason) {
      if (reason instanceof ApiError && reason.status === 409) {
        await client.invalidateQueries({ queryKey: ["authorization", tenant] });
      }
      busyRetry.note(reason, () => void mutate(action, done));
      setError(message(reason));
      return false;
    } finally {
      setBusy(false);
    }
  };
  const close = () => {
    if (!busy) {
      setEditor(null);
      setIssuing(false);
      setRevoking(null);
      setError("");
    }
  };
  const canRevoke =
    access.can("credential.read") && access.can("credential.revoke");
  const modal = (!!current && !!editor) || issuing || (canRevoke && !!revoking);
  return (
    <>
      <div className="grid min-w-0 gap-3">
        <p className="text-xs text-muted-foreground">
          {t("tenant")}{" "}
          <span className="font-mono text-foreground">{tenant}</span>
          {current && (
            <>
              {" · "}
              {t("revision")}{" "}
              <span className="font-mono tabular text-foreground">
                {current.revision}
              </span>
            </>
          )}
        </p>
        {!admissions.isError && (admissions.data?.length ?? 0) > 0 && (
          <Notice tone="warning" role="status">
            {t("transactionRevocationPending")}
          </Notice>
        )}
        {policyWarnings.map((warning) => (
          <Notice key={warning.code} tone="warning" role="status">
            {warning.code === "no_administrator_group"
              ? t("authPolicyNoAdministratorGroup")
              : warning.message}
          </Notice>
        ))}
        {error && !modal && <Alert {...busyRetry.alert}>{error}</Alert>}
        {access.can("policy.read") && snapshot.isPending && <Loading />}
        {access.can("policy.read") && snapshot.isError && !missing && (
          <Alert retry={() => void snapshot.refetch()}>
            {snapshot.error.message}
          </Alert>
        )}
      </div>
      {missing && <Hint>{t("authMissingPolicy")}</Hint>}
      {current && (
        <Panel
          title={t("authPolicyBundle")}
          action={
            access.can("policy.update") && (
              <Button
                variant="outline"
                size="sm"
                onClick={() => {
                  setError("");
                  setEditor(current);
                }}
              >
                {t("authEditPolicy")}
              </Button>
            )
          }
        >
          <BundleSummary snapshot={current} />
          <Disclosure summary={t("authCurrentDocument")}>
            <JsonView value={current.bundle} />
          </Disclosure>
        </Panel>
      )}
      {current && onDeleted && (
        <div className="w-full max-w-md">
          <DeleteTenantForm
            key={tenant}
            tenant={tenant}
            deleter="deployment_administrator"
            onDeleted={onDeleted}
          />
        </div>
      )}
      {current && access.deploymentAdministrator && (
        // A Tenant a Deployment Administrator created has nobody in it yet;
        // its first administrator joins through an Invitation issued here.
        <TenantInvitations
          tenant={tenant}
          assignable={assignableGroups(current.bundle)}
          canCreate={invitations}
          canApprove
          canRead
          canRevoke
        />
      )}
      {current && access.deploymentAdministrator && (
        <CompletionAttachmentLimits tenant={tenant} />
      )}
      <>
        {current && !access.deploymentAdministrator && (
          <EvaluationPanel
            key={current.revision}
            tenant={tenant}
            snapshot={current}
            record={access.deploymentAdministrator}
          />
        )}
        {/* Issuing is granted apart from reading: either opens the panel,
              and only reading shows the list. */}
        {(access.can("credential.read") || canIssue) && (
          <Panel
            title={t("authCredentials")}
            action={
              canIssue && (
                <Button
                  variant="outline"
                  size="sm"
                  onClick={() => {
                    setError("");
                    setIssued(null);
                    setIssuing(true);
                  }}
                >
                  {t("authIssueCredential")}
                </Button>
              )
            }
          >
            <Hint>{t("authCredentialsHelp")}</Hint>
            {access.can("credential.read") && credentials.isError && (
              <Alert>{credentials.error.message}</Alert>
            )}
            {access.can("credential.read") && credentials.isPending && (
              <Loading />
            )}
            {access.can("credential.read") &&
              !credentials.isError &&
              credentials.data?.length === 0 && <Empty />}
            {access.can("credential.read") &&
              !credentials.isError &&
              !!credentials.data?.length && (
                <RowList>
                  {credentials.data.map((credential) => (
                    <div
                      className="auth-row grid min-w-0 grid-cols-[minmax(0,1fr)_auto] items-center gap-x-4 gap-y-2 py-2 sm:grid-cols-[minmax(0,1fr)_auto_auto]"
                      key={credential.id}
                    >
                      <div className="grid min-w-0 gap-0.5">
                        <span className="truncate font-medium text-foreground">
                          {credential.subject}
                        </span>
                        <span className="truncate text-[11px] text-faint">
                          <time
                            className="font-mono"
                            dateTime={credential.created_at}
                          >
                            {new Date(credential.created_at).toLocaleString(
                              locale,
                            )}
                          </time>
                          {" · "}
                          {t("authExpires")}{" "}
                          <time
                            className="font-mono"
                            dateTime={credential.expires_at}
                          >
                            {new Date(credential.expires_at).toLocaleString(
                              locale,
                            )}
                          </time>
                          {credential.end_reason && (
                            <>
                              {" · "}
                              {credentialEndReason(t, credential.end_reason)}
                            </>
                          )}
                        </span>
                      </div>
                      <AccessBadge
                        value={
                          credential.revoked_at
                            ? "authRevoked"
                            : Date.parse(credential.expires_at) <=
                                credentials.dataUpdatedAt
                              ? "authExpired"
                              : Date.parse(credential.expires_at) <=
                                  credentials.dataUpdatedAt +
                                    7 * 24 * 60 * 60 * 1000
                                ? "authExpiringSoon"
                                : "authActive"
                        }
                      />
                      {!credential.revoked_at && canRevoke && (
                        <Button
                          variant="destructive"
                          size="sm"
                          className="col-span-2 justify-self-start sm:col-span-1"
                          disabled={busy}
                          onClick={() => {
                            setError("");
                            setRevoking(credential);
                          }}
                        >
                          {t("authRevoke")}
                        </Button>
                      )}
                    </div>
                  ))}
                </RowList>
              )}
          </Panel>
        )}
        {(access.can("peer_mapping.read") ||
          access.can("peer_mapping.update")) && (
          <PeerMappings
            tenant={tenant}
            credentials={mappingCredentials}
            readable={access.can("peer_mapping.read")}
            editable={access.can("peer_mapping.update")}
          />
        )}
        {current && !access.deploymentAdministrator && (
          <HistoryPanel
            key={`${tenant}-revisions`}
            tenant={tenant}
            kind="revisions"
          />
        )}
        {access.can("decision.read") && (
          <HistoryPanel
            key={`${tenant}-decisions`}
            tenant={tenant}
            kind="decisions"
          />
        )}
        {access.can("decision.read") && (
          <SafetyStopHistory key={`${tenant}-safety-stops`} tenant={tenant} />
        )}
      </>
      {current && editor && (
        <Modal title={t("authEditPolicy")} close={close}>
          <PolicyEditor
            snapshot={editor}
            busy={busy}
            error={error}
            errorActions={busyRetry.alert}
            save={async (bundle) => {
              await mutate(
                async () => {
                  const saved = await authorizationReplace(path, {
                    expected_revision: editor.revision,
                    bundle,
                  });
                  setPolicyWarnings(saved.warnings);
                },
                () => setEditor(null),
              );
            }}
          />
        </Modal>
      )}
      {issuing && (
        <Modal title={t("authIssueCredential")} close={close}>
          <form
            className="grid min-w-0 gap-3"
            onSubmit={(event) => {
              event.preventDefault();
              const data = new FormData(event.currentTarget);
              void mutate(async () => {
                const value = await authorizationIssueCredential(path, {
                  subject: String(data.get("subject")),
                  expires_in_seconds: Number(data.get("seconds")),
                });
                setIssuing(false);
                setIssued(value);
                setIssuedChoices((previous) => [
                  ...previous.filter((item) => item.id !== value.credential.id),
                  value.credential,
                ]);
              });
            }}
          >
            {error && <Alert {...busyRetry.alert}>{error}</Alert>}
            <div className="grid gap-3 sm:grid-cols-2">
              <Field label={t("authSubject")}>
                <NativeSelect name="subject" required className="font-mono">
                  {issueSubjects.map((id) => (
                    <option key={id}>{id}</option>
                  ))}
                </NativeSelect>
              </Field>
              <Field label={t("authLifetime")}>
                <Input
                  name="seconds"
                  type="number"
                  required
                  min={1}
                  max={2592000}
                  defaultValue={3600}
                  className="font-mono tabular"
                />
              </Field>
            </div>
            <div className="flex justify-end gap-2 border-t border-border pt-4">
              <Button disabled={busy}>{t("authIssueCredential")}</Button>
            </div>
          </form>
        </Modal>
      )}
      {issued && (
        <Modal title={t("authIssuedCredential")} close={() => setIssued(null)}>
          <div className="grid min-w-0 gap-3">
            <Notice tone="warning">{t("authTokenOnce")}</Notice>
            <Facts
              items={[
                [t("tenant"), <span className="font-mono">{tenant}</span>],
                [
                  t("authSubject"),
                  <span className="font-mono">
                    {issued.credential.subject}
                  </span>,
                ],
              ]}
            />
            <Field label={t("authIssuedToken")}>
              <Textarea
                readOnly
                value={issued.token}
                autoComplete="off"
                spellCheck={false}
                rows={4}
                className="font-mono text-xs break-all"
                onFocus={(event) => event.target.select()}
              />
            </Field>
            <div className="flex justify-end border-t border-border pt-4">
              <Button variant="outline" onClick={() => setIssued(null)}>
                {t("authDismissToken")}
              </Button>
            </div>
          </div>
        </Modal>
      )}
      {revoking && canRevoke && (
        <Modal title={t("authRevoke")} close={close}>
          <div className="grid min-w-0 gap-3">
            <p className="text-[13px] leading-relaxed text-muted-foreground">
              {t("authRevokeHelp")}
            </p>
            <Facts
              items={[
                [
                  t("authSubject"),
                  <span className="font-mono">{revoking.subject}</span>,
                ],
                [
                  t("createdAt"),
                  <time className="font-mono" dateTime={revoking.created_at}>
                    {new Date(revoking.created_at).toLocaleString(locale)}
                  </time>,
                ],
              ]}
            />
            {error && <Alert {...busyRetry.alert}>{error}</Alert>}
            <div className="flex flex-wrap justify-end gap-2 border-t border-border pt-4">
              <Button variant="outline" disabled={busy} onClick={close}>
                {t("cancel")}
              </Button>
              <Button
                variant="destructive"
                disabled={busy}
                onClick={() =>
                  void mutate(async () => {
                    await authorizationRevokeCredential(path, revoking.id);
                    if (issued?.credential.id === revoking.id) setIssued(null);
                    setRevoking(null);
                  })
                }
              >
                {t("authConfirmRevoke")}
              </Button>
            </div>
          </div>
        </Modal>
      )}
    </>
  );
}

function BundleSummary({ snapshot }: { snapshot: Snapshot }) {
  const { t } = useI18n();
  return (
    <MetricRow className="border-y">
      {(
        [
          ["revision", snapshot.revision],
          ["authSubjects", Object.keys(snapshot.bundle.subjects ?? {}).length],
          ["authGroups", Object.keys(snapshot.bundle.groups ?? {}).length],
          ["authRoles", Object.keys(snapshot.bundle.roles ?? {}).length],
          ["authRules", snapshot.bundle.policies?.length ?? 0],
        ] as const
      ).map(([label, value]) => (
        <Metric key={label} label={t(label)} value={value} />
      ))}
    </MetricRow>
  );
}

function PolicyEditor({
  snapshot,
  busy,
  error,
  errorActions,
  save,
}: {
  snapshot: Snapshot;
  errorActions: { retry?: () => void; retryDisabled?: boolean };
  busy: boolean;
  error: string;
  save: (bundle: PolicyBundle) => Promise<void>;
}) {
  const { t } = useI18n();
  const [draft, setDraft] = useState(pretty(snapshot.bundle));
  const [review, setReview] = useState<PolicyBundle | null>(null);
  const [invalid, setInvalid] = useState("");
  return (
    <form
      className="grid min-w-0 gap-3"
      onSubmit={(event) => {
        event.preventDefault();
        setInvalid("");
        if (review) {
          void save(review);
          return;
        }
        try {
          const bundle = jsonObject(draft);
          if (
            bundle.tenant !== snapshot.bundle.tenant ||
            (bundle.policies !== undefined &&
              !Array.isArray(bundle.policies)) ||
            ["subjects", "groups", "roles"].some(
              (key) =>
                bundle[key] !== undefined &&
                (bundle[key] === null ||
                  typeof bundle[key] !== "object" ||
                  Array.isArray(bundle[key])),
            )
          )
            throw new Error("authInvalidBundle");
          setReview(bundle as unknown as PolicyBundle);
        } catch {
          setInvalid(t("authInvalidBundle"));
        }
      }}
    >
      <p className="text-[13px] leading-relaxed text-muted-foreground">
        {t("authPolicyHelp")}
      </p>
      <Facts
        items={[
          [
            t("tenant"),
            <span className="font-mono">{snapshot.bundle.tenant}</span>,
          ],
          [
            t("authExpectedRevision"),
            <span className="font-mono tabular">{snapshot.revision}</span>,
          ],
        ]}
      />
      {(error || invalid) && (
        <Alert {...(error ? errorActions : {})}>{error || invalid}</Alert>
      )}
      {review ? (
        <>
          <Notice tone="warning">{t("authReviewHelp")}</Notice>
          <BundleSummary
            snapshot={{ bundle: review, revision: snapshot.revision + 1 }}
          />
          <JsonView value={review} />
        </>
      ) : (
        <Field label={t("authPolicyJson")}>
          <Textarea
            required
            rows={20}
            spellCheck={false}
            className="font-mono text-xs"
            value={draft}
            onChange={(event) => setDraft(event.target.value)}
          />
        </Field>
      )}
      <div className="flex flex-wrap justify-end gap-2 border-t border-border pt-4">
        {review && (
          <Button
            variant="outline"
            type="button"
            disabled={busy}
            onClick={() => setReview(null)}
          >
            {t("authBackToEdit")}
          </Button>
        )}
        <Button disabled={busy}>
          {t(review ? "authApplyPolicy" : "authReviewPolicy")}
        </Button>
      </div>
    </form>
  );
}

function DecisionView({ decision }: { decision: Decision }) {
  const { t } = useI18n();
  const Icon = decision.allowed ? ShieldCheck : ShieldX;
  return (
    <div
      className={cn(
        "auth-decision grid min-w-0 gap-3 rounded-lg border p-4",
        decision.allowed
          ? "border-success/30 bg-success-soft"
          : "border-destructive/30 bg-destructive-soft",
      )}
      role="status"
    >
      <div
        className={cn(
          "flex items-center gap-2",
          decision.allowed ? "text-success" : "text-destructive",
        )}
      >
        <Icon aria-hidden className="size-5 shrink-0" />
        <span className="text-[15px] font-semibold">
          {t(decision.allowed ? "authAllowed" : "authDenied")}
        </span>
      </div>
      <Facts
        className="sm:grid-cols-[minmax(0,8rem)_minmax(0,1fr)]"
        items={[
          [t("authDecisionReason"), t(`authReason_${decision.reason}`)],
          [
            t("revision"),
            <span className="font-mono tabular">{decision.revision}</span>,
          ],
          [
            t("authMatchedPolicies"),
            <span className="font-mono">
              {decision.matched_policies.join(", ") || "-"}
            </span>,
          ],
          [
            t("authEffectiveRoles"),
            <span className="font-mono">
              {decision.effective_roles.join(", ") || "-"}
            </span>,
          ],
        ]}
      />
    </div>
  );
}

function EvaluationPanel({
  tenant,
  snapshot,
  record,
}: {
  tenant: string;
  snapshot: Snapshot;
  /** Whether the caller may save a scenario to the decision log, which only
   *  a Deployment Administrator may: a saved scenario is indistinguishable
   *  from a real decision there. */
  record: boolean;
}) {
  const { t } = useI18n();
  const client = useQueryClient();
  const [decision, setDecision] = useState<Decision | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const [audit, setAudit] = useState(false);
  return (
    <Panel title={t("authEvaluate")}>
      <form
        className="grid min-w-0 gap-5 lg:grid-cols-[minmax(0,1.15fr)_minmax(0,1fr)]"
        onChange={() => {
          setDecision(null);
          setError("");
        }}
        onSubmit={(event) => {
          event.preventDefault();
          if (busy) return;
          const data = new FormData(event.currentTarget);
          setError("");
          setDecision(null);
          let input: Evaluation;
          try {
            input = {
              subject: String(data.get("subject")),
              action: String(data.get("action")),
              resource: {
                tenant,
                kind: String(data.get("kind")),
                id: String(data.get("resource")),
                attributes: jsonObject(String(data.get("attributes"))),
              },
              environment: jsonObject(String(data.get("environment"))),
            };
          } catch {
            setError(t("authJsonObject"));
            return;
          }
          setBusy(true);
          const evaluate = audit
            ? authorizationEvaluate
            : authorizationSimulate;
          void evaluate(encodeURIComponent(tenant), input)
            .then((value) => {
              setDecision(value);
              if (audit)
                void client.invalidateQueries({
                  queryKey: ["authorization", tenant, "decisions"],
                });
            })
            .catch((reason) =>
              setError(
                reason instanceof Error ? reason.message : String(reason),
              ),
            )
            .finally(() => setBusy(false));
        }}
      >
        <div className="grid min-w-0 content-start gap-3">
          <fieldset
            disabled={busy}
            className="grid min-w-0 gap-3 sm:grid-cols-2"
          >
            <Field label={t("authSubject")}>
              <NativeSelect name="subject" required className="font-mono">
                {Object.keys(snapshot.bundle.subjects ?? {}).map((id) => (
                  <option key={id}>{id}</option>
                ))}
              </NativeSelect>
            </Field>
            <Field label={t("authAction")}>
              <Input
                name="action"
                required
                defaultValue="thread.read"
                className="font-mono"
              />
            </Field>
            <Field label={t("authResourceKind")}>
              <Input
                name="kind"
                required
                defaultValue="thread"
                className="font-mono"
              />
            </Field>
            <Field label={t("authResourceId")}>
              <Input
                name="resource"
                required
                defaultValue="example"
                className="font-mono"
              />
            </Field>
            <Field label={t("authResourceAttributes")}>
              <Textarea
                name="attributes"
                defaultValue="{}"
                rows={3}
                spellCheck={false}
                className="font-mono text-xs"
                required
              />
            </Field>
            <Field label={t("authEnvironment")}>
              <Textarea
                name="environment"
                defaultValue="{}"
                rows={3}
                spellCheck={false}
                className="font-mono text-xs"
                required
              />
            </Field>
          </fieldset>
          <div className="flex flex-wrap items-center gap-x-4 gap-y-2">
            <Button disabled={busy}>
              {t(audit ? "authEvaluateRecord" : "authDryRun")}
            </Button>
            {record && (
              <Check
                checked={audit}
                disabled={busy}
                onChange={(event) => setAudit(event.target.checked)}
              >
                {t("authRecordDecision")}
              </Check>
            )}
          </div>
        </div>
        <div className="grid min-w-0 content-start gap-3">
          {error && <Alert>{error}</Alert>}
          {decision ? (
            <DecisionView decision={decision} />
          ) : (
            <div className="rounded-lg border border-dashed border-border-strong p-4">
              <Hint>{t("authEvaluateHelp")}</Hint>
            </div>
          )}
        </div>
      </form>
    </Panel>
  );
}

type SafetyStopRecord = {
  id: string;
  run_id: string;
  action: "pause" | "cancel";
  actor_kind: "shared_bearer" | "browser";
  identity_id: string | null;
  reason: string;
  operation_id: string;
  outcome: "accepted" | "no_op";
  created_at: string;
};

/** Deployment Administrators' Safety Stops of this Tenant's Runs, with their reasons (ADR 0101). */
function SafetyStopHistory({ tenant }: { tenant: string }) {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const [page, setPage] = useState(0);
  const query = useQuery({
    queryKey: ["authorization", tenant, "safety-stops", page],
    queryFn: () =>
      apiFetch<SafetyStopRecord[]>(
        `/api/authorization/${encodeURIComponent(tenant)}/safety-stops?offset=${page * PAGE_SIZE}&limit=${PAGE_SIZE}`,
      ),
    refetchInterval: 5000,
  });
  const records = !query.isError ? query.data : undefined;
  return (
    <Panel title={ja ? "安全停止の履歴" : "Safety Stop history"}>
      {query.isError && <Alert>{query.error.message}</Alert>}
      {query.isPending && <Loading />}
      {records?.length === 0 && (
        <p className="text-xs text-muted-foreground">
          {ja ? "安全停止の記録はありません。" : "No Safety Stops recorded."}
        </p>
      )}
      {!!records?.length && (
        <RowList>
          {records.map((record) => (
            <HistoryRow
              className="auth-history"
              key={record.id}
              time={new Date(record.created_at).toLocaleString(locale)}
              summary={
                <>
                  <span className="font-mono">
                    {record.action} · {record.outcome}
                  </span>
                  <span className="text-muted-foreground">
                    {" · "}
                    {record.actor_kind === "browser"
                      ? (record.identity_id ?? "")
                      : ja
                        ? "共有トークン"
                        : "shared token"}
                  </span>
                </>
              }
            >
              <RecordView value={record} />
            </HistoryRow>
          ))}
        </RowList>
      )}
      <Pager
        page={page + 1}
        previous={{
          disabled: page === 0 || query.isFetching,
          go: () => setPage(page - 1),
        }}
        next={{
          disabled: records?.length !== PAGE_SIZE || query.isFetching,
          go: () => setPage(page + 1),
        }}
      />
    </Panel>
  );
}

function HistoryPanel({
  tenant,
  kind,
}: {
  tenant: string;
  kind: "revisions" | "decisions";
}) {
  const { t, locale } = useI18n();
  const [cursors, setCursors] = useState([0]);
  const after = cursors[cursors.length - 1];
  const query = useQuery({
    queryKey: ["authorization", tenant, kind, after],
    queryFn: () =>
      kind === "revisions"
        ? authorizationRevisions(encodeURIComponent(tenant), {
            after,
            limit: PAGE_SIZE,
          })
        : authorizationDecisions(encodeURIComponent(tenant), {
            after,
            limit: PAGE_SIZE,
            include_counts: true,
          }),
    refetchInterval: 5000,
  });
  const records = !query.isError ? query.data : undefined;
  const next = Number(
    object(records?.at(-1))[kind === "revisions" ? "revision" : "sequence"],
  );
  return (
    <Panel
      title={t(
        kind === "revisions" ? "authRevisionHistory" : "authDecisionHistory",
      )}
    >
      {kind === "decisions" && (
        <p className="text-xs text-muted-foreground">
          {t("authDecisionHistoryCoalesced")}
        </p>
      )}
      {query.isError && <Alert>{query.error.message}</Alert>}
      {query.isPending && <Loading />}
      {records?.length === 0 && (
        <p className="text-xs text-muted-foreground">{t("authNoHistory")}</p>
      )}
      {!!records?.length && (
        <RowList>
          {records.map((value, index) => {
            const record = object(value);
            const entry = historyEntry(record);
            return (
              <HistoryRow
                className="auth-history"
                key={String(record.sequence ?? record.revision ?? index)}
                time={
                  record.created_at
                    ? new Date(String(record.created_at)).toLocaleString(locale)
                    : ""
                }
                summary={
                  kind === "revisions" ? (
                    <>
                      {t("revision")}{" "}
                      <span className="font-mono tabular">
                        {String(record.revision)}
                      </span>
                      <span className="text-muted-foreground">
                        {" · "}
                        {String(record.actor)}
                      </span>
                    </>
                  ) : (
                    <>
                      {entry.kind === "decision" ? (
                        <AccessBadge
                          value={entry.allowed ? "authAllowed" : "authDenied"}
                        />
                      ) : entry.kind === "unknown" ? (
                        t("authUnknownEntry")
                      ) : (
                        <span className="block whitespace-normal break-words">
                          <strong>
                            {t(
                              entry.kind === "auxiliary_denial"
                                ? "authAuxiliaryDenial"
                                : "authCountUpdate",
                            )}{" "}
                            #{entry.parent}
                          </strong>
                          {" · "}
                          {t(
                            entry.complete
                              ? "authFinalTotal"
                              : "authLowerBound",
                          )}
                          {" · "}
                          {t("authEvaluations")}{" "}
                          {entry.evaluations.toLocaleString(locale)}
                          {" · "}
                          {t("authReuses")}{" "}
                          {entry.reuses.toLocaleString(locale)}
                        </span>
                      )}{" "}
                      <span className="font-mono">
                        {String(record.subject)} · {String(record.action)}
                      </span>
                    </>
                  )
                }
              >
                <RecordView value={value} />
              </HistoryRow>
            );
          })}
        </RowList>
      )}
      <Pager
        page={cursors.length}
        previous={{
          disabled: cursors.length === 1 || query.isFetching,
          go: () => setCursors(cursors.slice(0, -1)),
        }}
        next={{
          disabled:
            records?.length !== PAGE_SIZE ||
            !Number.isSafeInteger(next) ||
            next <= after ||
            query.isFetching,
          go: () => setCursors([...cursors, next]),
        }}
      />
    </Panel>
  );
}
