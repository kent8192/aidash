import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import {
  CheckCircle2,
  History,
  RotateCcw,
  ShieldX,
  Trash2,
} from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import { refreshRegistry, registry } from "../api/queries";
import type { TenantImage, Workspace } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import {
  Check,
  formClass,
  Hint,
  Notice,
  StateBadge,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatBytes, formatDateTime } from "../format";
import { useTenant } from "../tenants/context";
import { Modal, useCopy, useI18n } from "../ui";
import { imageCopy } from "./copy";
import { InspectionPanel } from "./inspection-panel";

export const ImageDetails = ({ image }: { image: TenantImage }) => {
  const copy = useCopy(imageCopy);
  const { locale } = useI18n();
  const client = useQueryClient();
  const { tenant, workspaces, administers } = useTenant();
  const agents = useQuery(registry.agents(tenant.id));
  const [approvingWs, setApprovingWs] = useState<Workspace | null>(null);
  const [removing, setRemoving] = useState(false);

  const retry = useMutation({
    mutationFn: () => api.images.retry(tenant.id, image.id),
    onSuccess: () => refreshRegistry(client, tenant.id, "images"),
  });

  const withdraw = useMutation({
    mutationFn: (wsId: string) => api.workspaceImages.withdraw(wsId, image.id),
    onSuccess: () => refreshRegistry(client, tenant.id, "images"),
  });

  const remove = useMutation({
    mutationFn: () => api.images.remove(tenant.id, image.id),
    onSuccess: async () => {
      setRemoving(false);
      await refreshRegistry(client, tenant.id, "images");
    },
  });

  const memberWorkspaces = workspaces.filter((ws) => ws.is_member);
  const canApproveNow =
    Boolean(image.digest) &&
    image.status === "ready" &&
    image.withdrawal === null &&
    (image.decision === "allow" || image.decision === "approval_required");

  const referencingAgents = (agents.data ?? [])
    .filter((a) => a.base_image === `custom/${image.name}`)
    .map((a) => a.name);

  return (
    <div className="grid gap-4 text-xs">
      {image.withdrawal && (
        <Notice>
          <p className="font-medium text-destructive">
            {copy.withdrawals[image.withdrawal.kind]}: {image.withdrawal.reason}
          </p>
          {image.withdrawal.grace_until && (
            <p className="text-muted-foreground">
              {formatDateTime(image.withdrawal.grace_until, locale)}
            </p>
          )}
        </Notice>
      )}
      {image.status === "held" && image.status_reason && (
        <Notice>
          {copy.holdReasons[image.status_reason] ?? image.status_reason}
        </Notice>
      )}
      {(image.status === "failed" || image.status === "rejected") &&
        image.status_reason && (
          <Notice>
            <p className="text-destructive">{image.status_reason}</p>
          </Notice>
        )}

      <dl className="grid gap-2 sm:grid-cols-2">
        <div>
          <dt className="text-faint">{copy.sourceReference}</dt>
          <dd className="break-all font-mono text-[11px]">{image.reference}</dd>
        </div>
        <div>
          <dt className="text-faint">{copy.digest}</dt>
          <dd className="break-all font-mono text-[11px]">
            {image.digest ?? "—"}
          </dd>
        </div>
        <div>
          <dt className="text-faint">{copy.platforms}</dt>
          <dd className="flex flex-wrap gap-1.5">
            {image.platforms.length === 0
              ? "—"
              : image.platforms.map((plat) => (
                  <StateBadge key={plat.digest} tone="neutral">
                    {plat.os}/{plat.architecture} (
                    {plat.has_python
                      ? copy.pythonAvailable
                      : copy.pythonMissing}
                    )
                  </StateBadge>
                ))}
          </dd>
        </div>
        <div>
          <dt className="text-faint">{copy.size}</dt>
          <dd className="tabular">{formatBytes(image.size_bytes, locale)}</dd>
        </div>
        <div>
          <dt className="text-faint">{copy.visibility}</dt>
          <dd>{image.is_public ? copy.publicImage : copy.privateImage}</dd>
        </div>
        <div>
          <dt className="text-faint">{copy.lastUsed}</dt>
          <dd className="tabular">
            {image.last_used_at
              ? formatDateTime(image.last_used_at, locale)
              : copy.neverUsed}
          </dd>
        </div>
      </dl>

      <div className="flex flex-wrap gap-2">
        {administers &&
          (image.status === "failed" || image.status === "held") && (
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={retry.isPending}
              onClick={() => retry.mutate()}
            >
              <RotateCcw aria-hidden />
              {copy.retry}
            </Button>
          )}
        {administers && (
          <Button asChild variant="outline" size="sm">
            <Link
              to="/t/$tenant/audit"
              params={{ tenant: tenant.id }}
              search={{ subject: image.id }}
            >
              <History aria-hidden />
              {copy.auditLink}
            </Link>
          </Button>
        )}
        {administers && (
          <Button
            type="button"
            variant="ghost"
            size="sm"
            className="ml-auto text-destructive"
            onClick={() => setRemoving(true)}
          >
            <Trash2 aria-hidden />
            {copy.remove}
          </Button>
        )}
      </div>

      <div className="grid gap-2 border-t border-border pt-3">
        <h4 className="text-xs font-semibold text-foreground">
          {copy.approvalsTitle}
        </h4>
        <Hint>{copy.approvalsHint}</Hint>
        {!canApproveNow && administers && <Hint>{copy.approveBlocked}</Hint>}
        <div className="grid gap-1.5">
          {memberWorkspaces.map((ws) => {
            const approval = image.approvals.find(
              (a) => a.workspace_id === ws.id && a.digest === image.digest,
            );
            return (
              <div
                key={ws.id}
                className="flex flex-wrap items-center justify-between gap-2 rounded border border-border px-2.5 py-2"
              >
                <div className="flex items-center gap-2">
                  <span className="font-medium text-foreground">
                    {ws.label}
                  </span>
                  <StateBadge tone={approval ? "success" : "neutral"}>
                    {approval ? copy.approved : copy.notApproved}
                  </StateBadge>
                </div>
                {administers &&
                  (approval ? (
                    <Button
                      type="button"
                      variant="ghost"
                      size="sm"
                      disabled={withdraw.isPending}
                      onClick={() => withdraw.mutate(ws.id)}
                    >
                      <ShieldX aria-hidden />
                      {copy.withdrawApproval}
                    </Button>
                  ) : (
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      disabled={!canApproveNow}
                      onClick={() => setApprovingWs(ws)}
                    >
                      <CheckCircle2 aria-hidden />
                      {copy.approve}
                    </Button>
                  ))}
              </div>
            );
          })}
        </div>
      </div>

      <InspectionPanel image={image} />

      {approvingWs && image.digest && (
        <ApproveImageDialog
          workspace={approvingWs}
          image={image}
          digest={image.digest}
          close={() => setApprovingWs(null)}
          onApproved={() => {
            setApprovingWs(null);
            void refreshRegistry(client, tenant.id, "images");
          }}
        />
      )}

      {removing && (
        <Modal
          title={copy.removeTitle(image.name)}
          close={() => setRemoving(false)}
        >
          <form
            className={formClass}
            onSubmit={onSubmit(() => remove.mutate())}
          >
            <p className="text-xs text-muted-foreground">{copy.removeBody}</p>
            {referencingAgents.length > 0 && (
              <Notice>
                {copy.removeUsedByAgents(referencingAgents.join(", "))}
              </Notice>
            )}
            <FormFooter
              label={copy.removeAction}
              pending={remove.isPending}
              error={remove.error}
              cancel={() => setRemoving(false)}
            />
          </form>
        </Modal>
      )}
    </div>
  );
};

const ApproveImageDialog = ({
  workspace,
  image,
  digest,
  close,
  onApproved,
}: {
  workspace: Workspace;
  image: TenantImage;
  digest: string;
  close: () => void;
  onApproved: () => void;
}) => {
  const copy = useCopy(imageCopy);
  const [ack, setAck] = useState<string[]>([]);
  const requiredHigh =
    image.decision === "approval_required" ? image.high_ids : [];
  const allAcknowledged = requiredHigh.every((id) => ack.includes(id));

  const approve = useMutation({
    mutationFn: () =>
      api.workspaceImages.approve(workspace.id, image.id, {
        digest,
        acknowledge: ack,
      }),
    onSuccess: onApproved,
  });

  const toggle = (id: string, checked: boolean) => {
    setAck((prev) =>
      checked ? [...prev, id] : prev.filter((item) => item !== id),
    );
  };

  return (
    <Modal title={copy.approveTitle(image.name, workspace.label)} close={close}>
      <form className={formClass} onSubmit={onSubmit(() => approve.mutate())}>
        <p className="break-all font-mono text-xs text-muted-foreground">
          {copy.approveDigestNote(digest)}
        </p>
        {requiredHigh.length > 0 && (
          <>
            <Notice>{copy.approveHighWarning}</Notice>
            <div className="grid gap-1.5">
              {requiredHigh.map((id) => (
                <Check
                  key={id}
                  name="acknowledge"
                  value={id}
                  checked={ack.includes(id)}
                  onChange={(e) => toggle(id, e.target.checked)}
                >
                  <code className="text-xs">{id}</code>
                </Check>
              ))}
            </div>
          </>
        )}
        <FormFooter
          label={copy.approveAction}
          pending={approve.isPending}
          disabled={!allAcknowledged}
          error={approve.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
};
