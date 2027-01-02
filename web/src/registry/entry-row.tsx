import {
  Container,
  Play,
  Puzzle,
  Sparkles,
  SquareTerminal,
} from "lucide-react";
import { useState, type ReactNode } from "react";
import { AgentDetails } from "../agents/agent-details";
import { agentCopy } from "../agents/copy";
import {
  engineKindOf,
  engineObstacle,
  type EngineSupply,
} from "../agents/engine";
import { EngineMark, useEngineName } from "../agents/engine-mark";
import { SkillDetails } from "../agents/skill-details";
import type { AgentEngine, Script } from "../api/types";
import { FoldRow } from "../components/fold-row";
import { StateBadge } from "../components/patterns";
import { Button } from "../components/ui/button";
import { AgentSignInDetails } from "../connections/agent-sign-in";
import { ConnectionDetails } from "../connections/connection-details";
import {
  connectionCopy,
  planCopy,
  planTone,
  signInCopy,
  signInTone,
} from "../connections/copy";
import { ModelDetails, usePayer } from "../connections/model-details";
import { connectionTone } from "../connections/model";
import { PlanDetails } from "../connections/plan-details";
import { ProviderMark } from "../connections/provider-mark";
import { imageCopy } from "../images/copy";
import { ImageDetails } from "../images/image-details";
import { pluginCopy } from "../plugins/copy";
import { verdictOf } from "../plugins/model";
import { PluginDetails } from "../plugins/plugin-details";
import { languageNames, scriptLabel } from "../scripts/model";
import { RunDialog } from "../scripts/run-dialog";
import { ScriptDetails } from "../scripts/script-details";
import { useTenant } from "../tenants/context";
import { localized, useCopy } from "../ui";
import { registryCopy } from "./copy";
import { kindOf, nameOf, type RegistryEntry } from "./model";

const iconClass = "size-4 shrink-0 text-muted-foreground";

/** What a row says of its item before it is opened. */
type Summary = {
  mark: ReactNode;
  aside?: string;
  badges?: ReactNode;
  note?: string;
};
const useSummary = (
  entry: RegistryEntry,
  supply: EngineSupply | undefined,
): Summary => {
  const agents = useCopy(agentCopy);
  const plugins = useCopy(pluginCopy);
  const images = useCopy(imageCopy);
  const connections = useCopy(connectionCopy);
  const signIns = useCopy(signInCopy);
  const plans = useCopy(planCopy);
  const engineName = useEngineName();
  const payer = usePayer();
  const obstacle = (engine: AgentEngine) => {
    const found = supply && engineObstacle(engine, supply);
    return (
      found && <StateBadge tone="warning">{agents.obstacles[found]}</StateBadge>
    );
  };
  switch (entry.kind) {
    case "agents": {
      const { engine, description } = entry.item;
      const kind = engineKindOf(engine);
      const model =
        engine.kind === "internal_model"
          ? supply?.models.find(({ id }) => id === engine.model_id)
          : undefined;
      return {
        mark: <EngineMark kind={kind} provider={model?.provider} />,
        aside:
          engine.kind === "internal_model"
            ? (model?.label ?? engineName(kind))
            : [engineName(kind), engine.model].filter(Boolean).join(" "),
        badges: obstacle(engine),
        note: description,
      };
    }
    case "skills":
      return {
        mark: <Sparkles aria-hidden className={iconClass} />,
        aside: entry.item.version,
        note: entry.item.description,
      };
    case "plugins": {
      const { enabled, package: pack } = entry.item;
      return {
        mark: <Puzzle aria-hidden className={iconClass} />,
        aside: pack.version ?? undefined,
        badges: (
          <>
            <StateBadge tone={enabled ? "success" : "neutral"}>
              {enabled ? plugins.enabled : plugins.notEnabled}
            </StateBadge>
            {verdictOf(entry.item) === "failed" && (
              <StateBadge tone="danger">{plugins.verdicts.failed}</StateBadge>
            )}
          </>
        ),
        note: [...pack.skills, ...Object.keys(pack.servers)].join(", "),
      };
    }
    case "scripts":
      return {
        mark: <SquareTerminal aria-hidden className={iconClass} />,
        aside: languageNames[entry.item.language],
        note: entry.item.description,
      };
    case "images": {
      const img = entry.item;
      const shortDigest = img.digest
        ? `sha256:${img.digest.replace(/^sha256:/, "").slice(0, 12)}`
        : undefined;
      return {
        mark: <Container aria-hidden className={iconClass} />,
        aside: shortDigest,
        badges: (
          <>
            <StateBadge
              tone={
                img.status === "ready"
                  ? "success"
                  : img.status === "failed" || img.status === "rejected"
                    ? "danger"
                    : "warning"
              }
            >
              {images.statuses[img.status] ?? img.status}
            </StateBadge>
            {img.withdrawal && (
              <StateBadge
                tone={img.withdrawal.kind === "retired" ? "warning" : "danger"}
              >
                {images.withdrawals[img.withdrawal.kind]}
              </StateBadge>
            )}
            {img.decision && img.decision !== "allow" && (
              <StateBadge
                tone={
                  img.decision === "approval_required" ? "warning" : "danger"
                }
              >
                {images.decisions[img.decision]}
              </StateBadge>
            )}
          </>
        ),
        note: img.reference,
      };
    }
    case "connections": {
      const { provider, account, state, name } = entry.item;
      return {
        mark: <ProviderMark provider={provider} />,
        aside:
          account ??
          (provider.toLowerCase() === name.toLowerCase()
            ? undefined
            : provider),
        badges: state !== "active" && (
          <StateBadge tone={connectionTone[state]}>
            {connections.states[state]}
          </StateBadge>
        ),
      };
    }
    case "models":
      return {
        mark: <ProviderMark provider={entry.item.provider} />,
        aside: entry.item.slug,
        badges: obstacle({ kind: "internal_model", model_id: entry.id }),
        note: connections.paidThrough(payer(entry.item)),
      };
    case "sign_in": {
      const state = entry.item?.state ?? "none";
      return {
        mark: <EngineMark kind={entry.id} />,
        aside: entry.item?.account_label ?? signIns.pays[entry.id],
        badges: (
          <StateBadge tone={signInTone[state]}>
            {signIns.states[state]}
          </StateBadge>
        ),
      };
    }
    case "plan": {
      const state = entry.item?.connection?.state ?? "none";
      return {
        mark: <ProviderMark provider="openai" />,
        aside: plans.pays,
        badges: entry.item && (
          <StateBadge tone={planTone[state]}>{plans.states[state]}</StateBadge>
        ),
      };
    }
  }
};

const Details = ({ entry }: { entry: RegistryEntry }) => {
  switch (entry.kind) {
    case "agents":
      return <AgentDetails agent={entry.item} />;
    case "skills":
      return <SkillDetails skill={entry.item} />;
    case "plugins":
      return <PluginDetails plugin={entry.item} />;
    case "scripts":
      return <ScriptDetails script={entry.item} />;
    case "images":
      return <ImageDetails image={entry.item} />;
    case "connections":
      return <ConnectionDetails connection={entry.item} />;
    case "models":
      return <ModelDetails model={entry.item} />;
    case "sign_in":
      return <AgentSignInDetails harness={entry.id} profile={entry.item} />;
    case "plan":
      return <PlanDetails />;
  }
};

/** Anything in the Registry as one row that opens where it stands. */
export const EntryRow = ({
  entry,
  supply,
  named,
  changed,
  open,
  toggle,
}: {
  entry: RegistryEntry;
  supply: EngineSupply | undefined;
  /** Whether to say its kind, which a list of one kind says already. */
  named: boolean;
  /** Whether the Tenant Configurator wrote it in the open session. */
  changed: boolean;
  open: boolean;
  toggle: () => void;
}) => {
  const copy = useCopy(registryCopy);
  const { mark, aside, badges, note } = useSummary(entry, supply);
  return (
    <FoldRow
      name={nameOf(entry)}
      mark={mark}
      aside={aside}
      badges={
        <>
          {badges}
          {changed && <StateBadge tone="brand">{copy.changed}</StateBadge>}
        </>
      }
      note={note}
      marked={changed}
      end={
        <>
          {named && (
            <span className="text-xs text-faint @max-xl/main:hidden">
              {copy.kinds[kindOf(entry)]}
            </span>
          )}
          {entry.kind === "scripts" && <RunButton script={entry.item} />}
        </>
      }
      open={open}
      toggle={toggle}
    >
      <Details entry={entry} />
    </FoldRow>
  );
};

const runText = localized(
  { run: "Run", runNamed: (script: string) => `Run ${script}` },
  { run: "実行", runNamed: (script) => `${script} を実行` },
);
/** Runs a Script by hand. It needs a Workspace whose data it works with. */
const RunButton = ({ script }: { script: Script }) => {
  const copy = useCopy(runText);
  const { workspaces } = useTenant();
  const [running, setRunning] = useState(false);
  if (!workspaces.some(({ is_member }) => is_member)) return null;
  return (
    <>
      <Button
        type="button"
        variant="outline"
        size="sm"
        aria-label={copy.runNamed(scriptLabel(script))}
        onClick={() => setRunning(true)}
      >
        <Play aria-hidden />
        {copy.run}
      </Button>
      {running && <RunDialog script={script} close={() => setRunning(false)} />}
    </>
  );
};
