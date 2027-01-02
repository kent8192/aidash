import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Download, RefreshCw } from "lucide-react";
import { api } from "../api/client";
import { refreshRegistry, registry } from "../api/queries";
import type { DependencyFinding, TenantImage } from "../api/types";
import { Loaded } from "../components/form";
import { Hint, StateBadge } from "../components/patterns";
import { Button } from "../components/ui/button";
import { formatDateTime } from "../format";
import { useTenant } from "../tenants/context";
import { useCopy, useI18n, type StatusTone } from "../ui";
import { imageCopy } from "./copy";

const severityTone = (severity?: string | null): StatusTone => {
  switch (severity) {
    case "critical":
      return "danger";
    case "high":
    case "unknown":
      return "warning";
    default:
      return "neutral";
  }
};

const findingLabel = (f: DependencyFinding): string => {
  if (f.id) return f.id;
  return f.reason.kind;
};

export const InspectionPanel = ({ image }: { image: TenantImage }) => {
  const copy = useCopy(imageCopy);
  const { locale } = useI18n();
  const { tenant, administers } = useTenant();
  const client = useQueryClient();
  const inspection = useQuery(registry.imageInspection(tenant.id, image.id));

  const recheck = useMutation({
    mutationFn: () => api.images.recheck(tenant.id, image.id),
    onSuccess: async () => {
      await refreshRegistry(client, tenant.id, "images");
      await client.invalidateQueries(
        registry.imageInspection(tenant.id, image.id),
      );
    },
  });

  const downloadSbom = async (platform: string) => {
    const res = await api.images.sbom(tenant.id, image.id, { platform });
    const blob = await res.blob();
    const url = URL.createObjectURL(blob);
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = `${image.name}-${platform.replace("/", "-")}-sbom.json`;
    anchor.click();
    URL.revokeObjectURL(url);
  };

  return (
    <div className="grid gap-3 border-t border-border pt-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4 className="text-xs font-semibold text-foreground">
          {copy.inspectionTitle}
        </h4>
        {administers && image.digest && (
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={recheck.isPending}
            onClick={() => recheck.mutate()}
          >
            <RefreshCw aria-hidden />
            {copy.recheck}
          </Button>
        )}
      </div>

      <Loaded query={inspection}>
        {(data) => (
          <div className="grid gap-3 text-xs">
            <dl className="grid gap-2 sm:grid-cols-2">
              {data.advisories_version && (
                <div>
                  <dt className="text-faint">{copy.advisoriesFeed}</dt>
                  <dd className="font-mono text-[11px]">
                    {data.advisories_version}
                    {data.matched_at
                      ? ` (${formatDateTime(data.matched_at, locale)})`
                      : ""}
                  </dd>
                </div>
              )}
              {data.rules_version && (
                <div>
                  <dt className="text-faint">{copy.rulesFeed}</dt>
                  <dd className="font-mono text-[11px]">
                    {data.rules_version}
                    {data.scanned_at
                      ? ` (${formatDateTime(data.scanned_at, locale)})`
                      : ""}
                  </dd>
                </div>
              )}
              {data.scan_verdict && (
                <div>
                  <dt className="text-faint">{copy.scanVerdict}</dt>
                  <dd>
                    <StateBadge
                      tone={
                        data.scan_verdict === "clean"
                          ? "success"
                          : data.scan_verdict === "malware"
                            ? "danger"
                            : "warning"
                      }
                    >
                      {data.scan_verdict}
                    </StateBadge>
                  </dd>
                </div>
              )}
              {data.valid_until && (
                <div>
                  <dt className="text-faint">{copy.validUntil}</dt>
                  <dd className="tabular">
                    {formatDateTime(data.valid_until, locale)}
                  </dd>
                </div>
              )}
            </dl>

            {data.platforms.length > 0 && (
              <div className="flex flex-wrap gap-2">
                {data.platforms.map((plat) => {
                  const key = `${plat.os}/${plat.arch}`;
                  return (
                    <Button
                      key={key}
                      type="button"
                      variant="outline"
                      size="sm"
                      onClick={() => void downloadSbom(key)}
                    >
                      <Download aria-hidden />
                      {copy.downloadSbom(key)}
                    </Button>
                  );
                })}
              </div>
            )}

            {data.findings.length === 0 ? (
              <Hint>{copy.noFindings}</Hint>
            ) : (
              <div className="overflow-x-auto rounded border border-border">
                <table className="w-full text-left text-[11px]">
                  <thead className="border-b border-border bg-muted/30 text-faint">
                    <tr>
                      <th className="px-2 py-1.5 font-medium">
                        {copy.severity}
                      </th>
                      <th className="px-2 py-1.5 font-medium">
                        {copy.findingId}
                      </th>
                      <th className="px-2 py-1.5 font-medium">
                        {copy.component}
                      </th>
                      <th className="px-2 py-1.5 font-medium">
                        {copy.decision}
                      </th>
                    </tr>
                  </thead>
                  <tbody className="divide-y divide-border">
                    {data.findings.map((finding, idx) => (
                      <tr key={`${findingLabel(finding)}-${idx}`}>
                        <td className="px-2 py-1.5">
                          <StateBadge tone={severityTone(finding.severity)}>
                            {finding.severity
                              ? copy.severities[finding.severity]
                              : finding.reason.kind}
                          </StateBadge>
                        </td>
                        <td className="px-2 py-1.5 font-mono">
                          {findingLabel(finding)}
                        </td>
                        <td className="px-2 py-1.5 font-mono">
                          {finding.component
                            ? `${finding.component}${finding.version ? `@${finding.version}` : ""}`
                            : "—"}
                        </td>
                        <td className="px-2 py-1.5">
                          {finding.waived_by ? (
                            <StateBadge tone="neutral">
                              {copy.waived}
                            </StateBadge>
                          ) : (
                            copy.decisions[finding.decision]
                          )}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </div>
        )}
      </Loaded>
    </div>
  );
};
