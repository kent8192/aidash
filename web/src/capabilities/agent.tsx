import { Input } from "../components/ui/input";
import { panelClass } from "./display";
import { Alert, Hint } from "../components/patterns";
import { NativeSelect } from "../components/ui/native-select";
import { Button } from "../components/ui/button";
import { useRef, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch } from "../transport";
import type { BindingPolicy } from "../agent-bindings";
import type { Entry } from "../types";
import { Field, useI18n } from "../ui";
import { post } from "./client";
import {
  CapabilityConfiguration,
  emptyCore,
  type CoreConfiguration,
} from "./configuration";
import { SecretReadiness } from "./secret-readiness";
import type { SecretReadinessFact } from "./secret-readiness-model";
type Agent = Pick<
  Entry,
  "id" | "version" | "kind" | "name" | "installation"
> & {
  config: Partial<CoreConfiguration> & BindingPolicy;
};

// Deployment definitions (ADR 0033) and Marketplace installations cannot be
// saved as owner-authored versions through Agent capability configuration.
function configurableAgents(entries: Agent[]) {
  return entries.filter(
    (entry) =>
      entry.kind === "agent" &&
      !entry.installation &&
      !entry.id.startsWith("aidash.") &&
      !entry.id.startsWith("core.") &&
      !entry.id.startsWith("provider.openrouter."),
  );
}

export function AgentCapabilities() {
  const { locale } = useI18n();
  const ja = locale === "ja-JP";
  const client = useQueryClient();
  const query = useQuery({
    queryKey: ["core-configurable-agents"],
    queryFn: ({ signal }) =>
      apiFetch<Agent[]>("/api/registry?kind=agent", { signal }),
    select: configurableAgents,
    retry: false,
  });
  const session = useQuery({
    queryKey: ["core-binding-node"],
    queryFn: ({ signal }) =>
      apiFetch<{ node_id: string }>("/api/session", { signal }),
    retry: false,
  });
  const [agent, setAgent] = useState<Agent>();
  const readiness = useQuery({
    queryKey: ["agent-secret-readiness", agent?.id, agent?.version],
    queryFn: ({ signal }) =>
      apiFetch<SecretReadinessFact[]>(
        `/api/registry/${encodeURIComponent(agent!.id)}/${encodeURIComponent(agent!.version)}/secret-readiness`,
        { signal },
      ),
    enabled: !!agent,
    retry: false,
  });
  const [configuration, setConfiguration] =
    useState<CoreConfiguration>(emptyCore);
  const [version, setVersion] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [saved, setSaved] = useState("");
  const request = useRef<{ signature: string; key: string } | undefined>(
    undefined,
  );
  return (
    <details className={panelClass}>
      <summary>
        {ja
          ? "Agent の実行機能・Skill・参照原本"
          : "Agent capabilities, Skills and original references"}
      </summary>
      <Field label={ja ? "設定を引き継ぐ Agent" : "Source Agent version"}>
        <NativeSelect
          value={agent ? `${agent.id}@${agent.version}` : ""}
          onChange={(e) => {
            const next = query.data?.find(
              (a) => `${a.id}@${a.version}` === e.target.value,
            );
            setAgent(next);
            setSaved("");
            setConfiguration({
              bindings: next?.config.bindings ?? [],
              remove_default: next?.config.remove_default ?? [],
            });
            setVersion(
              next?.version.replace(/(\d+)$/, (n) => String(Number(n) + 1)) ??
                "",
            );
          }}
        >
          <option value="">{ja ? "Agent を選択" : "Select an Agent"}</option>
          {query.data?.map((a) => (
            <option key={`${a.id}@${a.version}`} value={`${a.id}@${a.version}`}>
              {a.name.ja ?? a.name.en ?? a.id} · {a.version}
            </option>
          ))}
        </NativeSelect>
      </Field>
      {agent && (
        <>
          <Field
            label={ja ? "保存する新しいバージョン" : "New immutable version"}
          >
            <Input
              value={version}
              onChange={(e) => setVersion(e.target.value)}
            />
          </Field>
          <CapabilityConfiguration
            node={session.data?.node_id}
            policy={agent.config}
            value={configuration}
            change={setConfiguration}
          />
          {readiness.isError && <Alert>{readiness.error.message}</Alert>}
          {readiness.data && <SecretReadiness facts={readiness.data} />}
          <p>
            {ja
              ? "変更にはこの Agent の設定権限が必要です。保存後も新バージョンの利用承認が必要で、機能を有効にするだけでは実行権限は増えません。"
              : "Configuring this Agent requires permission. The new version still needs catalog approval; enabling a feature creates no execution grant."}
          </p>
          <Button
            variant="outline"
            type="button"
            disabled={busy || !version || version === agent.version}
            onClick={async () => {
              setBusy(true);
              setError("");
              try {
                const body = {
                  source_version: agent.version,
                  new_version: version,
                  ...configuration,
                };
                const path = `/agents/${encodeURIComponent(agent.id)}/capabilities`;
                const signature = JSON.stringify([path, body]);
                if (request.current?.signature !== signature)
                  request.current = {
                    signature,
                    key: crypto.randomUUID(),
                  };
                await post(path, {
                  ...body,
                  idempotency_key: request.current.key,
                });
                setSaved(
                  ja
                    ? `${version} を保存しました。管理者の利用承認後に選択できます。`
                    : `Saved ${version}. It becomes available after catalog approval.`,
                );
                await client.invalidateQueries({
                  queryKey: ["core-configurable-agents"],
                });
              } catch (e) {
                setError(String(e));
              } finally {
                setBusy(false);
              }
            }}
          >
            {ja ? "新しいバージョンとして保存" : "Save a new version"}
          </Button>
        </>
      )}
      {saved && <Hint role="status">{saved}</Hint>}
      {(error || query.isError) && (
        <Alert>{error || query.error?.message}</Alert>
      )}
    </details>
  );
}
