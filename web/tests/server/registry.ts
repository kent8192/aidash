/** The Tenant Registry, and what one Workspace can use of it. */
import type * as Api from "../../src/api/types.ts";
import * as data from "../workspace-data.ts";
import {
  asAdministrator,
  asSolePerson,
  found,
  here,
  inTenant,
  isMember,
  newId,
  once,
  refuse,
  same,
  stamp,
  tenantRoute as tenant,
  workspaceRoute as ws,
  type Call,
  type InTenant,
  type Routes,
} from "./call.ts";
import type { Registry, World } from "./world.ts";

const plan = `${tenant}/plan-connections/chatgpt`;
const profile = `${tenant}/external-agent-profiles/:harness`;
const plugin = `${tenant}/plugins/:plugin`;
const pluginData = `${ws}/plugin-data/:agent/:plugin`;

type Kind =
  | "connections"
  | "models"
  | "skills"
  | "agents"
  | "plugins"
  | "scripts";

const allows = ({ workspace_scope }: Api.Connection, workspace: string) =>
  workspace_scope.kind === "all" ||
  workspace_scope.workspace_ids.includes(workspace);
/** The part of the Registry whose Connections a Workspace may use. */
const usable = (registry: Registry, workspace: string): Registry => {
  const connections = registry.connections.filter(
    (connection) =>
      connection.state !== "revoked" && allows(connection, workspace),
  );
  const reaches = (id: string | null) =>
    id === null || connections.some((connection) => connection.id === id);
  const models = registry.models.filter(
    ({ source }) =>
      source?.kind !== "connection" || reaches(source.connection_id),
  );
  return {
    ...registry,
    connections,
    models,
    agents: registry.agents.filter(({ engine }) =>
      engine.kind === "internal_model"
        ? models.some(({ id }) => id === engine.model_id)
        : reaches(engine.connection_id),
    ),
    plugins: registry.plugins.filter(({ enabled }) => enabled),
  };
};
const asListed = (kind: Kind, registry: Registry) =>
  kind === "models" ? { models: registry.models } : registry[kind];

/** The two lists of one kind, and what an administrator can do to a row. */
const lists = (...kinds: Kind[]): Routes => {
  return Object.fromEntries(
    kinds.flatMap((kind) => [
      [
        `GET ${tenant}/${kind}`,
        (call: Call) => asListed(kind, inTenant(call).registry),
      ],
      [
        `GET ${ws}/${kind}`,
        (call: Call) => {
          const { registry, workspace } = here(call);
          return asListed(kind, usable(registry, workspace.id));
        },
      ],
    ]),
  );
};
const removal = (kind: Exclude<Kind, "plugins">): Routes => {
  return {
    [`DELETE ${tenant}/${kind}/:id`]: (call) => {
      const { registry } = asAdministrator(call);
      const row = found(
        (registry[kind] as { id: string }[]).find(
          ({ id }) => id === call.params.id,
        ),
      );
      (registry[kind] as { id: string }[]) = (
        registry[kind] as { id: string }[]
      ).filter((entry) => entry !== row);
    },
  };
};
/** A change of a definition is another version of it. */
const change = <T extends { id: string; version: string }>(
  { params, body }: Call,
  rows: T[],
): T => {
  const row = found(rows.find(({ id }) => id === params.id));
  return Object.assign(row, body, { version: String(Number(row.version) + 1) });
};

/** A person's own subscription pays only in their Personal Tenant. */
const checkEngine = (
  { tenant, registry }: InTenant,
  engine: Api.AgentEngine,
): void => {
  if (engine.kind === "internal_model") {
    const model = found(
      registry.models.find(({ id }) => id === engine.model_id),
    );
    if (tenant.kind === "shared" && model.source?.kind === "chatgpt_plan")
      refuse(422, "personal_tenant_only");
    return;
  }
  if (engine.connection_id === null) {
    if (tenant.kind === "shared") refuse(422, "personal_tenant_only");
    return;
  }
  found(registry.connections.find(({ id }) => id === engine.connection_id));
};

const tryPlugin = (
  world: World,
  plugin: Api.Plugin,
  trial: Api.PluginTrial,
): Api.PluginCheck => {
  const { digest, findings } = plugin.package;
  const problems = trial.components.flatMap(
    (component): Api.PluginProblem[] => {
      const lost = findings.find(
        (finding) =>
          finding.outcome === "skipped" && same(finding.component, component),
      );
      if (lost)
        return [
          {
            problem: "skipped",
            component,
            reason: lost.reason,
            detail: lost.detail,
          },
        ];
      return typeof component === "object" &&
        "server" in component &&
        !trial.calls.some((tried) => tried.server === component.server)
        ? [{ problem: "untried", server: component.server }]
        : [];
    },
  );
  return { digest, findings, problems, checked_at: stamp(world) };
};
const openPlugin = (call: Call) =>
  found(
    asAdministrator(call).registry.plugins.find(
      ({ id }) => id === call.params.plugin,
    ),
  );
const keptData = (call: Call): Api.PluginData => {
  const { shelf } = here(call);
  const { agent: agent_id, plugin: plugin_id } = call.params;
  return (
    shelf.pluginData.find(
      (kept) => kept.agent_id === agent_id && kept.plugin_id === plugin_id,
    ) ?? { agent_id, plugin_id, version: 0, files: [], updated_at: null }
  );
};

const checkScript = (asked: Api.NewScript): void => {
  const effects = asked.declared_effects ?? [];
  const changes = effects.some((effect) =>
    ["records:write", "scripts:invoke"].includes(effect),
  );
  const known = effects.every((effect) =>
    /^(records:(read|write)|aidash:(tasks|files|members|agents|duties|usage)|scripts:invoke|external:\S+)$/.test(
      effect,
    ),
  );
  if (
    asked.examples.length === 0 ||
    !known ||
    (changes && asked.replay === "read_only")
  )
    refuse(422, "INVALID_SCRIPT");
};

export const registryRoutes: Routes = {
  ...lists("connections", "models", "skills", "agents", "plugins", "scripts"),

  [`POST ${tenant}/connections`]: (call) => {
    const { registry } = asAdministrator(call);
    const { credential, ...asked } = call.body as Api.NewConnection;
    if (asked.destinations.length === 0 || asked.operations.length === 0)
      refuse(422, "INVALID_CONNECTION");
    if (registry.connections.some(({ name }) => name === asked.name))
      refuse(409, "NAME_TAKEN");
    const made = data.connection({
      ...asked,
      id: newId(call.world),
      account: null,
      state: credential ? "active" : "pending",
      created_at: stamp(call.world),
    });
    registry.connections.push(made);
    return {
      ...made,
      authorization_url: credential
        ? null
        : "https://service.example.test/authorize",
    } satisfies Api.CreatedConnection;
  },
  [`PATCH ${tenant}/connections/:id`]: (call) => {
    const { registry } = asAdministrator(call);
    return Object.assign(
      found(registry.connections.find(({ id }) => id === call.params.id)),
      call.body,
    );
  },
  [`POST ${tenant}/connections/:id/secret`]: (call) => {
    const { registry } = asAdministrator(call);
    const { credential, destinations } = call.body as Api.ConnectionSecret;
    if (!credential) refuse(422, "INVALID_CREDENTIAL");
    return Object.assign(
      found(registry.connections.find(({ id }) => id === call.params.id)),
      { state: "active", ...(destinations && { destinations }) },
    );
  },
  ...removal("connections"),

  [`GET ${plan}`]: (call) => ({
    enabled: true,
    unavailable: null,
    connection: asSolePerson(call).registry.plan,
  }),
  [`PUT ${plan}`]: (call) => {
    const { registry } = asSolePerson(call);
    const { step } = call.body as { step: string };
    if (step === "authorize")
      return {
        attempt_id: newId(call.world),
        authorization_url: "https://chatgpt.example.test/authorize",
        redirect_uri: "http://127.0.0.1:1455/auth/callback",
        expires_at: data.minutes(10),
        listening: true,
      };
    registry.plan = { state: "active", revision: 1 };
    const completed = { outcome: "connected", connection: registry.plan };
    return step === "receive" ? { completed } : completed;
  },
  [`DELETE ${plan}`]: (call) => {
    asSolePerson(call).registry.plan = null;
    return { revoked: true };
  },

  [`GET ${tenant}/external-agent-profiles`]: (call) =>
    asSolePerson(call).registry.profiles,
  [`POST ${profile}/sign-in`]: (call) => {
    const { registry } = asSolePerson(call);
    const harness = call.params.harness as Api.AgentHarness;
    const known = registry.profiles.find((entry) => entry.harness === harness);
    if (known) known.state = "pending";
    else
      registry.profiles.push(
        data.profile({
          harness,
          state: "pending",
          account_label: null,
          credential_generation: 0,
          updated_at: stamp(call.world),
        }),
      );
    return {
      authorization_url: `https://${harness.replace("_", "-")}.example.test/authorize`,
      expires_at: data.minutes(10),
    } satisfies Api.ExternalAgentSignIn;
  },
  [`POST ${profile}/callback`]: (call) => {
    const { registry } = asSolePerson(call);
    const { callback_url } = call.body as Api.ExternalAgentCallback;
    if (!URL.canParse(callback_url) || !new URL(callback_url).search)
      refuse(422, "INVALID_CALLBACK");
    const kept = found(
      registry.profiles.find(({ harness }) => harness === call.params.harness),
    );
    return Object.assign(kept, {
      state: "active",
      account_label: "aki@example.test",
      credential_generation: kept.credential_generation + 1,
      updated_at: stamp(call.world),
    });
  },
  [`DELETE ${profile}`]: (call) => {
    const { registry } = asSolePerson(call);
    registry.profiles = registry.profiles.filter(
      ({ harness }) => harness !== call.params.harness,
    );
  },

  [`POST ${tenant}/models`]: (call) => {
    const open = asAdministrator(call);
    const asked = call.body as Api.NewModel;
    if (open.tenant.kind === "shared" && asked.source.kind === "chatgpt_plan")
      refuse(422, "personal_tenant_only");
    const made = data.model({ ...asked, id: newId(call.world) });
    open.registry.models.push(made);
    return made;
  },
  ...removal("models"),

  [`POST ${tenant}/agents`]: (call) => {
    const open = asAdministrator(call);
    const asked = call.body as Api.NewAgent;
    checkEngine(open, asked.engine);
    const made = data.agent({
      ...asked,
      id: newId(call.world),
      created_at: stamp(call.world),
    });
    open.registry.agents.push(made);
    return made;
  },
  [`PATCH ${tenant}/agents/:id`]: (call) => {
    const open = asAdministrator(call);
    const { engine } = call.body as Api.AgentPatch;
    if (engine) checkEngine(open, engine);
    const agent = change(call, open.registry.agents);
    agent.model_id =
      agent.engine.kind === "internal_model" ? agent.engine.model_id : null;
    return agent;
  },
  ...removal("agents"),

  [`POST ${tenant}/skills`]: (call) => {
    const { registry } = asAdministrator(call);
    const made = data.skill({
      ...(call.body as Api.NewSkill),
      id: newId(call.world),
      created_at: stamp(call.world),
    });
    registry.skills.push(made);
    return made;
  },
  [`PATCH ${tenant}/skills/:id`]: (call) =>
    change(call, asAdministrator(call).registry.skills),
  ...removal("skills"),

  [`POST ${tenant}/plugins`]: (call) => {
    const { registry, tenant } = asAdministrator(call);
    const { world } = call;
    const { source, workspace_id } = call.body as Api.NewPlugin;
    if (source.kind === "artifact") {
      // Only someone who can read the Artifact may copy it out of there.
      const from = found(
        world.workspaces.find(
          ({ id, tenant_id }) => id === workspace_id && tenant_id === tenant.id,
        ),
      );
      if (!isMember(world, from, call.me))
        refuse(403, "workspace_membership_required");
      const version = found(
        world.shelves[from.id].artifacts.find(
          (artifact) =>
            artifact.id === source.artifact_id &&
            artifact.version === source.version,
        ),
      );
      if (!version.files_manifest) refuse(422, "NOT_A_FOLDER");
    }
    const at = stamp(world);
    const made = data.plugin({
      id: newId(world),
      tenant_id: tenant.id,
      package: { source },
      created_at: at,
      updated_at: at,
    });
    registry.plugins.push(made);
    return made;
  },
  [`POST ${plugin}/test`]: (call) => {
    const tried = openPlugin(call);
    // What a test shows is kept beside the copy and enables nothing.
    tried.last_check = tryPlugin(
      call.world,
      tried,
      call.body as Api.PluginTrial,
    );
    return tried.last_check;
  },
  [`POST ${plugin}/enable`]: (call) =>
    Object.assign(openPlugin(call), call.body, {
      enabled: true,
      saved_by: call.me,
      updated_at: stamp(call.world),
    }),
  [`POST ${plugin}/disable`]: (call) =>
    Object.assign(openPlugin(call), {
      enabled: false,
      updated_at: stamp(call.world),
    }),
  [`GET ${pluginData}`]: keptData,
  [`PUT ${pluginData}`]: (call) => {
    const { shelf } = here(call);
    const kept = keptData(call);
    const asked = call.body as Api.NewPluginData;
    if (asked.expected_version !== kept.version)
      refuse(409, "DATA_MOVED", { current_version: kept.version });
    const saved = {
      ...kept,
      version: kept.version + 1,
      files: asked.files.map((file) => ({
        path: file.path,
        size_bytes: Buffer.from(file.content_base64, "base64").length,
      })),
      updated_at: stamp(call.world),
    };
    shelf.pluginData = [
      ...shelf.pluginData.filter((entry) => entry !== kept),
      saved,
    ];
    return saved;
  },

  [`POST ${tenant}/scripts`]: (call) => {
    const { registry } = asAdministrator(call);
    const asked = call.body as Api.NewScript;
    checkScript(asked);
    const made = data.script({
      ...asked,
      id: newId(call.world),
      created_at: stamp(call.world),
    });
    registry.scripts.push(made);
    return made;
  },
  [`PATCH ${tenant}/scripts/:id`]: (call) =>
    change(call, asAdministrator(call).registry.scripts),
  ...removal("scripts"),
  [`POST ${ws}/scripts/:id/invoke`]: (call) =>
    once(call, () => {
      const { registry } = here(call);
      const script = found(
        registry.scripts.find(({ id }) => id === call.params.id),
      );
      const { input } = call.body as Api.ScriptInvocation;
      return { output: call.world.runScript(script, input) };
    }),
};
