import { useQuery } from "@tanstack/react-query";
import { agentChoices } from "../duty-templates-model";
import { Hint, Notice } from "../components/patterns";
import { Badge } from "../components/ui/badge";
import { NativeSelect } from "../components/ui/native-select";
import { authorizationCatalog, registryList } from "../generated/aidash";
import type { AppReview } from "../generated/models";
import { useI18n } from "../ui";
import { AppDeclaredEffects } from "./app-effects";
import { tenantAppsCopy } from "./copy";
import { type ChosenAgents, placesToChoose } from "./model";

/** Everything an app version may do, as its approver decides on it. */
export function AppPermissions({
  appId,
  app,
  tenant,
  node,
  chosen,
  choose,
  disabled,
}: {
  appId: string;
  app: AppReview;
  tenant: string;
  /** The Node whose approvals decide which Agents may be chosen. */
  node: string;
  chosen: ChosenAgents;
  /** Absent when this person cannot approve the version. */
  choose?: (place: string, agent: string) => void;
  disabled: boolean;
}) {
  const { locale } = useI18n();
  const copy = tenantAppsCopy[locale];
  const open = placesToChoose(app);
  const agents = useQuery({
    queryKey: ["app-agents", tenant, node],
    queryFn: async () => {
      const [readable, approvals] = await Promise.all([
        registryList({ kind: "agent" }),
        authorizationCatalog(tenant, { node }),
      ]);
      // An Agent is chosen by name, so that its next version serves the app too.
      return [
        ...new Set(agentChoices(readable, approvals).map((agent) => agent.id)),
      ].sort((left, right) => left.localeCompare(right));
    },
    enabled: choose !== undefined && open.length > 0,
    retry: false,
  });
  return (
    <div className="grid min-w-0 gap-2">
      <AppDeclaredEffects
        appId={appId}
        declaredEffects={app.effects}
        bundledTools={app.tools.map((tool) => ({
          name: tool.name,
          declared_effects: tool.effects,
        }))}
        compact
      />
      <Hint>
        {copy.permissionNodes}:{" "}
        {app.nodes?.length ? app.nodes.join(", ") : copy.permissionEveryNode}
      </Hint>
      {app.agents.length > 0 && (
        <section
          aria-label={copy.permissionAgents}
          className="grid min-w-0 gap-2 rounded-md border border-border bg-surface px-3 py-2.5"
        >
          <h4 className="text-xs font-semibold text-foreground">
            {copy.permissionAgents}
          </h4>
          <ul className="grid min-w-0 gap-2">
            {app.agents.map((place) => {
              const settled = place.agent ?? place.kept;
              return (
                <li key={place.id} className="grid min-w-0 gap-1">
                  <span className="text-xs text-foreground">
                    {place.purpose}
                  </span>
                  {settled ? (
                    <span className="flex min-w-0 flex-wrap items-center gap-2">
                      <Badge tone="neutral" className="font-mono">
                        {settled}
                      </Badge>
                      {!place.agent && <Hint>{copy.permissionAgentKept}</Hint>}
                    </span>
                  ) : choose ? (
                    <NativeSelect
                      aria-label={copy.permissionChooseFor.replace(
                        "{purpose}",
                        place.purpose,
                      )}
                      value={chosen[place.id] ?? ""}
                      disabled={disabled || !agents.data}
                      onChange={(event) => choose(place.id, event.target.value)}
                    >
                      <option value="">{copy.permissionChooseAgent}</option>
                      {(agents.data ?? []).map((agent) => (
                        <option key={agent} value={agent}>
                          {agent}
                        </option>
                      ))}
                    </NativeSelect>
                  ) : (
                    <Hint>{copy.permissionAgentOpen}</Hint>
                  )}
                </li>
              );
            })}
          </ul>
          {agents.isError && (
            <Notice tone="warning">{copy.permissionAgentsUnreadable}</Notice>
          )}
          {agents.data?.length === 0 && (
            <Notice tone="warning">{copy.permissionNoAgents}</Notice>
          )}
        </section>
      )}
    </div>
  );
}
