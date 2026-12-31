import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { api } from "../api/client";
import { refreshRegistry } from "../api/queries";
import type { Plugin, PluginSource } from "../api/types";
import { ConfirmDialog } from "../components/form";
import { Disclosure, Facts, type Fact } from "../components/patterns";
import { Button } from "../components/ui/button";
import { useTenantPeople } from "../people";
import { Actions } from "../registry/actions";
import { useTenant } from "../tenants/context";
import { useCopy } from "../ui";
import { pluginCopy } from "./copy";
import { PluginDataDialog } from "./data-dialog";
import { EnableDialog } from "./enable-dialog";
import { verdictOf } from "./model";
import { CheckReport } from "./report";
import { TestDialog } from "./test-dialog";

const SourceName = ({ source }: { source: PluginSource }) => {
  const copy = useCopy(pluginCopy);
  switch (source.kind) {
    case "github":
      return (
        <a
          href={source.url}
          target="_blank"
          rel="noopener noreferrer"
          className="text-brand underline underline-offset-2"
        >
          {source.url.replace("https://github.com/", "")}
        </a>
      );
    case "marketplace":
      return copy.marketplace(source.plugin_id, source.version);
    case "artifact":
      return copy.artifact(source.artifact_id, source.version);
    case "authored":
      return copy.authored(source.digest.replace("sha256:", "").slice(0, 12));
  }
};

type Step = "test" | "enable" | "data" | "disable";

/** Where a Plugin comes from, what its last test showed, and the way to use it. */
export const PluginDetails = ({ plugin }: { plugin: Plugin }) => {
  const copy = useCopy(pluginCopy);
  const { tenant, administers } = useTenant();
  const { nameOf } = useTenantPeople();
  const [open, setOpen] = useState<Step>();
  const close = () => setOpen(undefined);
  const { package: pack, enabled, keeps_data, last_check, saved_by } = plugin;
  const verdict = verdictOf(plugin);
  const servers = Object.keys(pack.servers);
  const facts: Fact[] = [
    [copy.source, <SourceName key="source" source={pack.source} />, true],
    [copy.test, copy.verdicts[verdict]],
  ];
  if (pack.skills.length > 0) facts.push([copy.skills, pack.skills.join(", ")]);
  if (servers.length > 0) facts.push([copy.servers, servers.join(", ")]);
  if (pack.license) facts.push([copy.license, pack.license]);
  if (saved_by && tenant.kind === "shared")
    facts.push([copy.savedBy, nameOf(saved_by)]);
  if (enabled)
    facts.push([copy.data, keeps_data ? copy.keepsData : copy.noData]);
  const action = (step: Step, label: string, primary = false) => (
    <Button
      type="button"
      size="sm"
      variant={primary ? "default" : "outline"}
      aria-label={copy.label(label, pack.name)}
      onClick={() => setOpen(step)}
    >
      {label}
    </Button>
  );
  return (
    <>
      <Facts items={facts} />
      {last_check && (
        <Disclosure summary={copy.report}>
          <CheckReport check={last_check} />
        </Disclosure>
      )}
      {(administers || enabled) && (
        <Actions>
          {administers &&
            action("test", copy.runTest, !enabled && verdict !== "passed")}
          {administers &&
            !enabled &&
            action("enable", copy.enable, verdict === "passed")}
          {enabled && action("data", copy.manageData)}
          {administers && enabled && action("disable", copy.disable)}
        </Actions>
      )}
      {open === "test" && <TestDialog plugin={plugin} close={close} />}
      {open === "enable" && <EnableDialog plugin={plugin} close={close} />}
      {open === "data" && <PluginDataDialog plugin={plugin} close={close} />}
      {open === "disable" && <DisableDialog plugin={plugin} close={close} />}
    </>
  );
};

const DisableDialog = ({
  plugin,
  close,
}: {
  plugin: Plugin;
  close: () => void;
}) => {
  const copy = useCopy(pluginCopy);
  const client = useQueryClient();
  const { tenant } = useTenant();
  const disable = useMutation({
    mutationFn: () => api.plugins.disable(tenant.id, plugin.id),
    onSuccess: async () => {
      close();
      await refreshRegistry(client, tenant.id, "plugins");
    },
  });
  return (
    <ConfirmDialog
      title={copy.label(copy.disable, plugin.package.name)}
      label={copy.disable}
      destructive={false}
      pending={disable.isPending}
      error={disable.error}
      confirm={() => disable.mutate()}
      close={close}
    >
      <p>{copy.disableBody}</p>
    </ConfirmDialog>
  );
};
