import { reviewDocument } from "./topology/playbook";
import { PlaybookReading } from "./topology/playbook-view";
import { registryGet } from "./generated/aidash";
import { getTenantApp } from "./tenant-apps/api";
import { AppDeclaredEffects } from "./tenant-apps/app-effects";
import type { BundledScriptTool } from "./tenant-apps/model";
import {
  CatalogCarryOptions,
  type ApprovalScope,
} from "./catalog-carry-options";
import { useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import {
  authorizationCatalogRequestsMine,
  authorizationCatalogReview,
  authorizationCreateCatalogRequest,
  authorizationSubmitCatalogReview,
  authorizationWithdrawCatalogRequest,
} from "./generated/aidash";
import type {
  ApprovalReview,
  CatalogApprovalRequestView,
  CatalogRestriction,
  RequestEntityRef,
  ReviewItem,
} from "./generated/models";
import { ApiError } from "./transport";
import { useTenantAdministration } from "./tenant-administration";
import { Badge, useI18n } from "./ui";
import { Button } from "./components/ui/button";
import { Textarea } from "./components/ui/textarea";
import { Alert, Check, GroupChoice, Hint, Notice } from "./components/patterns";
import { restrictionLabel } from "./catalog-approval-model";
import {
  answeredRequest,
  canRequestAgain,
  consumerLabel,
  defaultSelection,
  itemKey,
  needsAction,
  needsAnotherApprover,
  requestActionKey,
  requestChanged,
  readApprovalRequests,
  requestForRoot,
  restrictionFor,
  reviewSubmission,
  statusKeys,
  submittable,
  type RestrictionEdits,
} from "./approval-review-model";

const statusTone = (status: ReviewItem["status"]) => {
  if (status === "approved") return "success" as const;
  if (status === "approvable" || status === "needs_marketplace_activation")
    return "warning" as const;
  if (status === "missing" || status === "provider_unavailable")
    return "danger" as const;
  return "neutral" as const;
};

function RestrictionEditor({
  assignable,
  value,
  save,
  cancel,
}: {
  assignable: string[];
  value: CatalogRestriction | null;
  save: (value: CatalogRestriction | null) => void;
  cancel: () => void;
}) {
  const { t } = useI18n();
  const [subjects, setSubjects] = useState(value?.subjects.join(", ") ?? "");
  const [groups, setGroups] = useState(value?.groups ?? []);
  return (
    <div className="grid gap-1.5 rounded-md border border-border bg-surface px-2.5 py-2">
      <label className="grid gap-1 text-xs">
        <span>{t("catalogRestrictionSubjects")}</span>
        <input
          className="min-w-0 rounded-md border border-border bg-background px-2 py-1 font-mono text-xs text-foreground"
          value={subjects}
          onChange={(event) => setSubjects(event.target.value)}
          placeholder="alice, acme/agents/writer@1.0.0"
        />
      </label>
      {assignable.length > 0 && (
        <div
          className="grid gap-1"
          role="group"
          aria-label={t("catalogRestrictionGroups")}
        >
          <span className="text-xs font-medium">
            {t("catalogRestrictionGroups")}
          </span>
          <GroupChoice
            groups={assignable}
            selected={groups}
            disabled={false}
            change={setGroups}
          />
        </div>
      )}
      <Hint>{t("catalogRestrictionHelp")}</Hint>
      <div className="flex flex-wrap gap-2">
        <Button
          size="sm"
          onClick={() => {
            const names = subjects
              .split(",")
              .map((name) => name.trim())
              .filter(Boolean);
            save(
              names.length === 0 && groups.length === 0
                ? null
                : { subjects: names, groups },
            );
          }}
        >
          {t("save")}
        </Button>
        <Button size="sm" variant="ghost" onClick={cancel}>
          {t("cancel")}
        </Button>
        <Button
          size="sm"
          variant="ghost"
          onClick={() => {
            setSubjects("");
            setGroups([]);
            save(null);
          }}
        >
          {t("catalogUnrestricted")}
        </Button>
      </div>
    </div>
  );
}

function RequestState({
  request,
  review,
  subject,
  busy,
  withdraw,
}: {
  request: CatalogApprovalRequestView;
  review: ApprovalReview;
  subject?: string;
  busy: boolean;
  withdraw: () => void;
}) {
  const { t } = useI18n();
  const changed = requestChanged(request, review);
  return (
    <Notice
      tone={changed || request.state === "declined" ? "warning" : "info"}
      role="status"
      className="approval-request-state"
    >
      <div className="grid gap-1">
        <span>{t(requestActionKey(request, review))}</span>
        {request.decline_reason && (
          <span className="text-xs">
            {t("approvalRequestDeclinedReason")}: {request.decline_reason}
          </span>
        )}
        {request.state === "open" &&
          !changed &&
          subject === request.requester && (
            <Button
              size="sm"
              variant="outline"
              disabled={busy}
              onClick={withdraw}
            >
              {t("approvalRequestWithdraw")}
            </Button>
          )}
      </div>
    </Notice>
  );
}

/** The server-driven Approval Review for one root on one Node. */
function AgentTaskModelNote({ item }: { item: ReviewItem }) {
  const { t } = useI18n();
  const model = (item as ReviewItem & { model?: unknown }).model;
  const entry = useQuery({
    queryKey: ["registry-entry", item.reference.id, item.reference.version],
    queryFn: () =>
      registryGet(
        encodeURIComponent(item.reference.id),
        encodeURIComponent(item.reference.version),
      ),
    enabled: model === undefined,
    retry: false,
  });
  return model === null ||
    (model === undefined && entry.data?.config?.model === null) ? (
    <Hint>
      {t("model")}: {t("taskStartModel")}
    </Hint>
  ) : null;
}

function AppItemEffects({ item }: { item: ReviewItem }) {
  const extended = item as ReviewItem & {
    declared_effects?: readonly string[];
    bundled_tools?: readonly BundledScriptTool[];
  };
  const hasDirect =
    Array.isArray(extended.declared_effects) ||
    Array.isArray(extended.bundled_tools);
  const app = useQuery({
    queryKey: ["tenant-app", item.reference.id],
    queryFn: ({ signal }) => getTenantApp(item.reference.id, signal),
    enabled: !hasDirect,
    retry: false,
  });
  const version = app.data?.versions.find(
    (candidate) => candidate.version === item.reference.version,
  );
  const declaredEffects =
    extended.declared_effects ?? version?.declared_effects;
  const bundledTools = extended.bundled_tools ?? version?.bundled_tools ?? [];
  if (declaredEffects === undefined && bundledTools.length === 0) return null;
  return (
    <AppDeclaredEffects
      appId={item.reference.id}
      declaredEffects={declaredEffects ?? []}
      bundledTools={bundledTools}
      compact
    />
  );
}

export function ApprovalReviewPanel({
  tenant,
  node,
  root,
  requestId,
  rootGroups,
  rootRestriction,
  initialCarryOver = true,
  initialScope = "deployment",
  subject,
  onClose,
  onChanged,
  onApproved,
}: {
  tenant: string;
  node: string;
  root: { id: string; version: string };
  requestId?: string;
  rootGroups?: string[];
  /** The root's restriction chosen before falling back to this review;
   *  `undefined` keeps the server's proposal, `null` clears it. */
  rootRestriction?: CatalogRestriction | null;
  initialCarryOver?: boolean;
  initialScope?: ApprovalScope;
  subject?: string;
  onClose?: () => void;
  onApproved?: () => void;
  onChanged?: () => void | Promise<void>;
}) {
  const { t, local, locale } = useI18n();
  const client = useQueryClient();
  const administration = useTenantAdministration(tenant);
  const assignable = administration.data?.assignable_groups ?? [];
  const review = useQuery({
    queryKey: ["catalog-review", tenant, node, root.id, root.version],
    queryFn: () =>
      authorizationCatalogReview(tenant, {
        node,
        entry: `${root.id}@${root.version}`,
      }),
    staleTime: 0,
    retry: false,
  });
  const mine = useQuery({
    queryKey: ["catalog-requests-mine", tenant, node],
    queryFn: () =>
      readApprovalRequests((offset) =>
        authorizationCatalogRequestsMine(tenant, { node, limit: 100, offset }),
      ),
    staleTime: 0,
    retry: false,
  });
  const [selection, setSelection] = useState<{
    digest: string;
    keys: string[];
  }>();
  const [edits, setEdits] = useState<RestrictionEdits>(() =>
    rootRestriction === undefined
      ? {}
      : { [itemKey({ reference: root })]: rootRestriction },
  );
  const [carryOver, setCarryOver] = useState(initialCarryOver);
  const [approvalScope, setApprovalScope] =
    useState<ApprovalScope>(initialScope);
  const [carryOptionsEdited, setCarryOptionsEdited] = useState(false);
  const [acknowledged, setAcknowledged] = useState<Record<string, boolean>>({});
  const [editing, setEditing] = useState<string | null>(null);
  const [reason, setReason] = useState("");
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState("");
  const [stale, setStale] = useState(false);
  const current = review.data;
  const rootPreferences = current?.items.find(
    (item) =>
      item.reference.id === root.id && item.reference.version === root.version,
  ) as
    | (ReviewItem & {
        carry_over?: boolean | null;
        scope?: ApprovalScope | null;
      })
    | undefined;
  const displayedCarry = carryOptionsEdited
    ? carryOver
    : (rootPreferences?.carry_over ?? carryOver);
  const modelRoot = rootPreferences?.kind === "model";
  const displayedScope = modelRoot
    ? "deployment"
    : carryOptionsEdited
      ? approvalScope
      : (rootPreferences?.scope ?? approvalScope);
  const selected =
    current === undefined
      ? []
      : selection?.digest === current.closure_digest
        ? selection.keys
        : defaultSelection(current);
  // An approval for every Node also needs each dependency on every Node. One
  // approved only here is approved again with the others, keeping its
  // restriction, so the Nodes that lack it get it too.
  const spreads = (item: ReviewItem) =>
    displayedScope === "deployment" &&
    item.status === "approved" &&
    item.can_approve &&
    !item.installation &&
    ((item as ReviewItem & { unapproved_nodes?: string[] }).unapproved_nodes
      ?.length ?? 0) > 0;
  const chosen =
    current === undefined || selected.length === 0
      ? selected
      : [
          ...selected,
          ...current.items
            .filter(spreads)
            .map(itemKey)
            .filter((key) => !selected.includes(key)),
        ];
  const documents = new Map(
    current?.items
      .filter((item) => item.kind === "playbook")
      .map((item) => [
        itemKey(item),
        item.digest && reviewDocument(item.playbook),
      ]),
  );
  const missingText = chosen.some(
    (key) => documents.has(key) && !documents.get(key),
  );
  const request = requestId
    ? mine.data?.requests.find((value) => value.id === requestId)
    : current
      ? requestForRoot(mine.data?.requests ?? [], current.root)
      : undefined;
  // Item-level authority comes from the server: a grant on specific
  // definitions is enough, without collection-wide `catalog.approve`.
  const canApproveAny = current?.items.some(needsAction) ?? false;
  const canSubmit =
    current !== undefined &&
    (canApproveAny || submittable(current, selected, edits));
  const askAnother = current !== undefined && needsAnotherApprover(current);
  const reload = async () => {
    const refreshed = await review.refetch();
    await mine.refetch();
    await client.invalidateQueries({ queryKey: ["registry-versions"] });
    await onChanged?.();
    return refreshed.data?.ready;
  };
  const submit = async () => {
    if (busy || !current || missingText) return;
    setBusy(true);
    setMessage("");
    setStale(false);
    try {
      const body = reviewSubmission(
        current,
        chosen,
        edits,
        answeredRequest(request, requestId),
        Object.fromEntries(
          current.items.map((item) => [
            itemKey(item),
            !!acknowledged[`${current.closure_digest}:${itemKey(item)}`],
          ]),
        ),
      );
      const optionsFor = (reference: RequestEntityRef) => {
        const item = current.items.find(
          (candidate) =>
            candidate.reference.id === reference.id &&
            candidate.reference.version === reference.version,
        ) as
          | (ReviewItem & {
              carry_over?: boolean | null;
              scope?: ApprovalScope | null;
              expected_node_revisions?: Record<string, number>;
              unapproved_nodes?: string[];
            })
          | undefined;
        // An item approved here is approved again only on the Nodes that
        // lack it; the others keep their approval as it is.
        const revisions =
          item !== undefined && spreads(item)
            ? Object.fromEntries(
                Object.entries(item.expected_node_revisions ?? {}).filter(
                  ([node]) => item.unapproved_nodes?.includes(node),
                ),
              )
            : item?.expected_node_revisions;
        // The panel shows one choice, the root's; every item gets it.
        return {
          ...(revisions && Object.keys(revisions).length > 0
            ? { expected_node_revisions: revisions }
            : {}),
          carry_over: displayedCarry,
          scope: item?.kind === "model" ? "deployment" : displayedScope,
        };
      };
      await authorizationSubmitCatalogReview(tenant, {
        ...body,
        items: (body.items ?? []).map((item) => {
          const reviewed = current.items.find(
            (candidate) =>
              candidate.reference.id === item.reference.id &&
              candidate.reference.version === item.reference.version,
          );
          const keepRestriction =
            reviewed !== undefined &&
            spreads(reviewed) &&
            !reviewed.widen &&
            !Object.prototype.hasOwnProperty.call(edits, itemKey(reviewed));
          return {
            ...item,
            ...(keepRestriction ? { restriction: reviewed.restriction } : {}),
            ...optionsFor(item.reference),
          };
        }),
        installations: (body.installations ?? []).map((item) => ({
          ...item,
          ...optionsFor(
            current.items.find(
              (reviewItem) =>
                reviewItem.installation?.installation === item.installation &&
                reviewItem.installation.revision === item.revision,
            )?.reference ?? current.root,
          ),
          provider_warning_acknowledged: current.items.some(
            (reviewItem) =>
              reviewItem.installation?.installation === item.installation &&
              reviewItem.installation.revision === item.revision &&
              !!acknowledged[
                `${current.closure_digest}:${itemKey(reviewItem)}`
              ],
          ),
        })),
        ...(rootGroups !== undefined ? { root_groups: rootGroups } : {}),
      });
      // The refreshed review may keep the same closure digest; start from its
      // actionable items again instead of resubmitting decided ones.
      // Edits on items left out of this submission stay pending for the next.
      const submitted = new Set(selected);
      setSelection(undefined);
      setEdits((edits) =>
        Object.fromEntries(
          Object.entries(edits).filter(([key]) => !submitted.has(key)),
        ),
      );
      if (await reload()) onApproved?.();
      setMessage(t("approvalReviewSubmitted"));
    } catch (error) {
      if (
        error instanceof ApiError &&
        error.status === 409 &&
        error.message.includes("APPROVAL_REVIEW_STALE")
      ) {
        setStale(true);
        await reload();
      } else if (
        error instanceof ApiError &&
        error.status === 409 &&
        error.message.includes("APPROVAL_REQUEST_STALE")
      ) {
        setStale(true);
        await reload();
      } else {
        setMessage(
          error instanceof ApiError && error.status === 403
            ? t("approvalReviewForbidden")
            : String(error),
        );
      }
    } finally {
      setBusy(false);
    }
  };
  const createRequest = async () => {
    if (busy || !current) return;
    setBusy(true);
    setMessage("");
    try {
      await authorizationCreateCatalogRequest(tenant, {
        node,
        root: current.root,
        reason,
      });
      setReason("");
      await mine.refetch();
      setMessage(t("approvalRequestCreated"));
    } catch (error) {
      setMessage(String(error));
    } finally {
      setBusy(false);
    }
  };
  const withdraw = async () => {
    if (busy || !request) return;
    setBusy(true);
    setMessage("");
    try {
      await authorizationWithdrawCatalogRequest(tenant, request.id);
      await mine.refetch();
      setMessage(t("approvalRequestWithdrawn"));
    } catch (error) {
      setMessage(String(error));
    } finally {
      setBusy(false);
    }
  };
  const choose = (key: string, value: boolean) => {
    if (!current) return;
    const next = value
      ? [...new Set([...selected, key])]
      : selected.filter((item) => item !== key);
    setSelection({ digest: current.closure_digest, keys: next });
  };
  if (review.isPending)
    return (
      <section
        className="approval-review grid gap-2"
        aria-label={t("approvalReview")}
      >
        <h4 className="text-[13px] font-semibold">{t("approvalReview")}</h4>
        <Hint>{t("approvalReviewLoading")}</Hint>
      </section>
    );
  if (review.isError || !current)
    return (
      <section
        className="approval-review grid gap-2"
        aria-label={t("approvalReview")}
      >
        <h4 className="text-[13px] font-semibold">{t("approvalReview")}</h4>
        <Alert>{t("approvalReviewUnavailable")}</Alert>
      </section>
    );
  return (
    <section
      className="approval-review grid min-w-0 gap-2 border-t border-border pt-4"
      aria-label={t("approvalReview")}
    >
      <div className="flex flex-wrap items-center gap-2">
        <h4 className="min-w-0 text-[13px] font-semibold text-foreground">
          {t("approvalReview")}
        </h4>
        <Badge value={t("approvalReviewNode") + ` · ${node}`} tone="neutral" />
        {onClose && (
          <Button size="sm" variant="ghost" onClick={onClose}>
            {t("close")}
          </Button>
        )}
      </div>
      <Hint>
        {t("approvalReviewRoot")}:{" "}
        <span className="font-mono">
          {root.id}@{root.version}
        </span>
      </Hint>
      {current.ready && <Notice role="status">{t("approvalRootReady")}</Notice>}
      {current.hidden > 0 && (
        <Notice tone="warning" role="status" className="approval-hidden">
          {t("approvalHiddenItems").replace("{count}", String(current.hidden))}
        </Notice>
      )}
      {stale && <Alert>{t("approvalReviewStale")}</Alert>}
      {requestId && current && <Hint>{t("approvalAnsweringRequest")}</Hint>}
      <ul className="divide-y divide-border rounded-md border border-border">
        {current.items.map((item) => {
          const key = itemKey(item);
          const comparison = item as ReviewItem & {
            previous_version?: string | null;
            consent_changes?: string[];
          };
          const document = documents.get(key);
          const checked = selected.includes(key);
          const spreading = chosen.includes(key) && spreads(item);
          const restriction =
            spreading &&
            !item.widen &&
            !Object.prototype.hasOwnProperty.call(edits, key)
              ? item.restriction
              : restrictionFor(item, edits);
          const actionable = needsAction(item);
          const editable =
            item.can_approve &&
            (needsAction(item) || item.status === "approved");
          return (
            <li
              className="approval-review-item grid min-w-0 gap-1.5 px-3 py-2.5"
              key={key}
              data-status={item.status}
            >
              <div className="flex min-w-0 flex-wrap items-center gap-2">
                {actionable ? (
                  <Check
                    checked={checked && (!documents.has(key) || !!document)}
                    disabled={busy || (documents.has(key) && !document)}
                    onChange={(event) => choose(key, event.target.checked)}
                  >
                    <span className="font-medium text-foreground">
                      {local(item.name) || item.reference.id}
                    </span>
                  </Check>
                ) : (
                  <span className="font-medium text-foreground">
                    {local(item.name) || item.reference.id}
                  </span>
                )}
                {item.kind === "playbook" &&
                  (document ? (
                    <PlaybookReading
                      playbook={document}
                      name={local(item.name)}
                    />
                  ) : (
                    <Alert>{t("approvalReviewUnavailable")}</Alert>
                  ))}
                {item.kind === "agent" && <AgentTaskModelNote item={item} />}
                <Badge value={item.kind} tone="neutral" />
                <span className="font-mono text-[11px] text-muted-foreground">
                  {item.reference.id}@{item.reference.version}
                </span>
                <Badge
                  value={t(statusKeys[item.status][0])}
                  tone={statusTone(item.status)}
                />
                {item.widen && (
                  <Badge value={t("approvalWidens")} tone="warning" />
                )}
              </div>
              {item.provider_warning &&
                item.can_approve &&
                !item.installation && (
                  <Notice tone="warning" className="provider-review-warning">
                    <p className="whitespace-pre-wrap">
                      {item.provider_warning}
                    </p>
                    <label>
                      <input
                        type="checkbox"
                        disabled={busy}
                        checked={
                          !!acknowledged[`${current.closure_digest}:${key}`]
                        }
                        onChange={(event) =>
                          setAcknowledged({
                            ...acknowledged,
                            [`${current.closure_digest}:${key}`]:
                              event.target.checked,
                          })
                        }
                      />{" "}
                      {locale === "ja-JP"
                        ? "このバージョンについて、上記の実行境界・保存期間・費用の条件を理解し、承認します。"
                        : "I acknowledge these execution, retention and spending conditions for this exact version."}
                    </label>
                  </Notice>
                )}
              {local(item.description) && (
                <Hint>{local(item.description)}</Hint>
              )}
              {String(item.kind) === "app" && <AppItemEffects item={item} />}
              {comparison.previous_version && (
                <Notice tone="warning" className="approval-consent-changes">
                  <span>
                    {locale === "ja-JP"
                      ? "前回承認したバージョンとの差分"
                      : "Changes from previously approved version"}
                    : {comparison.previous_version}
                  </span>
                  {comparison.consent_changes?.length ? (
                    <ul>
                      {comparison.consent_changes.map((change) => (
                        <li key={change}>{change}</li>
                      ))}
                    </ul>
                  ) : (
                    <span>
                      {locale === "ja-JP"
                        ? "同意に関わる変更はありません"
                        : "No consent changes"}
                    </span>
                  )}
                </Notice>
              )}
              <Hint>{t(statusKeys[item.status][1])}</Hint>
              {item.consumers.length > 0 && (
                <Hint>
                  {t("approvalUsedBy")}: {consumerLabel(item)}
                </Hint>
              )}
              {item.installation && (
                <Hint>
                  {t("approvalMarketplaceActivation")}:{" "}
                  <span className="font-mono">
                    {item.installation.installation} · r
                    {item.installation.revision}
                  </span>
                </Hint>
              )}
              {spreading && (
                <Hint>
                  {locale === "ja-JP"
                    ? `このNodeでは承認済みです。すべてのNodeで承認するため、未承認の${
                        (
                          item as ReviewItem & {
                            unapproved_nodes?: string[];
                          }
                        ).unapproved_nodes?.length ?? 0
                      }個のNodeでも承認します`
                    : `Approved on this Node. Approving every Node also approves it on the ${
                        (
                          item as ReviewItem & {
                            unapproved_nodes?: string[];
                          }
                        ).unapproved_nodes?.length ?? 0
                      } Nodes that lack it`}
                </Hint>
              )}
              <div className="flex min-w-0 flex-wrap items-center gap-2 text-[11px] text-muted-foreground">
                {!(
                  item.status === "needs_other_approver" &&
                  item.proposed_restriction === null &&
                  item.restriction === null
                ) && (
                  <span>
                    {t("approvalRestriction")}:{" "}
                    {restrictionLabel(restriction) || t("catalogUnrestricted")}
                  </span>
                )}
                {editable && (
                  <Button
                    size="sm"
                    variant="ghost"
                    onClick={() => setEditing(editing === key ? null : key)}
                  >
                    {t("approvalEditRestriction")}
                  </Button>
                )}
              </div>
              {editing === key && editable && (
                <RestrictionEditor
                  assignable={assignable}
                  value={restriction}
                  cancel={() => setEditing(null)}
                  save={(value) => {
                    setEdits((edits) => ({ ...edits, [key]: value }));
                    if (!selected.includes(key))
                      setSelection({
                        digest: current.closure_digest,
                        keys: [...selected, key],
                      });
                    setEditing(null);
                  }}
                />
              )}
            </li>
          );
        })}
      </ul>
      {message && <Notice role="status">{message}</Notice>}
      {canSubmit && (
        <CatalogCarryOptions
          carry={displayedCarry}
          setCarry={(value) => {
            if (!carryOptionsEdited) setApprovalScope(displayedScope);
            setCarryOptionsEdited(true);
            setCarryOver(value);
          }}
          deploymentOnly={modelRoot}
          scope={displayedScope}
          setScope={(value) => {
            if (!carryOptionsEdited) setCarryOver(displayedCarry);
            setCarryOptionsEdited(true);
            setApprovalScope(value);
          }}
          disabled={busy}
        />
      )}
      {canSubmit && (
        <div className="flex flex-wrap gap-2">
          <Button
            size="sm"
            disabled={
              busy ||
              missingText ||
              selected.length === 0 ||
              current.items.some(
                (item) =>
                  chosen.includes(itemKey(item)) &&
                  !!item.provider_warning &&
                  !item.installation &&
                  !acknowledged[`${current.closure_digest}:${itemKey(item)}`],
              )
            }
            onClick={() => void submit()}
          >
            {t("approvalApproveSelected")} ({chosen.length})
          </Button>
        </div>
      )}
      {request ? (
        <>
          <RequestState
            request={request}
            review={current}
            subject={subject}
            busy={busy}
            withdraw={() => void withdraw()}
          />
          {canRequestAgain(request, current) && (
            <div
              className="grid gap-1.5"
              role="group"
              aria-label={t("approvalRequest")}
            >
              <span className="text-xs font-semibold">
                {t("approvalRequest")}
              </span>
              <Textarea
                value={reason}
                disabled={busy}
                placeholder={t("approvalRequestReason")}
                onChange={(event) => setReason(event.target.value)}
              />
              <Button
                size="sm"
                disabled={busy || reason.trim().length === 0}
                onClick={() => void createRequest()}
              >
                {t("approvalRequestCreate")}
              </Button>
            </div>
          )}
        </>
      ) : (
        !current.ready &&
        (!canApproveAny || askAnother) && (
          <div
            className="grid gap-1.5"
            role="group"
            aria-label={t("approvalRequest")}
          >
            <span className="text-xs font-semibold">
              {t("approvalRequest")}
            </span>
            <Hint>{t("approvalRequestHelp")}</Hint>
            <Textarea
              value={reason}
              disabled={busy}
              placeholder={t("approvalRequestReason")}
              onChange={(event) => setReason(event.target.value)}
            />
            <Button
              size="sm"
              disabled={busy || reason.trim().length === 0}
              onClick={() => void createRequest()}
            >
              {t("approvalRequestCreate")}
            </Button>
          </div>
        )
      )}
    </section>
  );
}
