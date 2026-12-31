/** The Tenant Configurator: a play whose steps each test writes. */
import type * as Api from "../../src/api/types.ts";
import {
  asAdministrator,
  found,
  newId,
  refuse,
  stamp,
  stream,
  tenantRoute as tenant,
  wantsStream,
  type Call,
  type InTenant,
  type Routes,
} from "./call.ts";
import type { World } from "./world.ts";

const configurator = `${tenant}/configurator`;
const session = `${configurator}/sessions/:session`;

const vendors: Record<string, { harness: Api.AgentHarness; label: string }> = {
  anthropic: { harness: "claude_code", label: "Claude Code" },
  openai: { harness: "codex", label: "Codex" },
  google: { harness: "antigravity", label: "Antigravity" },
};
/** Everything that works now and could run the Configurator. */
function engines({ registry }: InTenant): Api.ConfiguratorEngineOption[] {
  const active = registry.connections.filter(({ state }) => state === "active");
  const models = registry.models.filter(({ source }) =>
    source?.kind === "connection"
      ? active.some(({ id }) => id === source.connection_id)
      : !source || registry.plan?.state === "active",
  );
  return [
    ...models.map(
      ({ id, label }): Api.ConfiguratorEngineOption => ({
        engine: { kind: "internal_model", model_id: id },
        label,
      }),
    ),
    ...registry.profiles
      .filter(({ state }) => state === "active")
      .map(
        ({ harness }): Api.ConfiguratorEngineOption => ({
          engine: {
            kind: "external_acp",
            harness,
            model: null,
            connection_id: null,
          },
          label: Object.values(vendors).find(
            (vendor) => vendor.harness === harness,
          )!.label,
        }),
      ),
    ...active.flatMap(({ id, provider }): Api.ConfiguratorEngineOption[] => {
      const vendor = vendors[provider];
      return vendor
        ? [
            {
              engine: {
                kind: "external_acp",
                harness: vendor.harness,
                model: null,
                connection_id: id,
              },
              label: vendor.label,
            },
          ]
        : [];
    }),
  ];
}

const openSession = (call: Call) =>
  found(
    asAdministrator(call).registry.sessions.find(
      (entry) => entry.session.id === call.params.session,
    ),
  );
type TurnEvent = { event: string; data: unknown };

/** Plays one turn: what it does to the world, and what it tells meanwhile. */
function play(
  world: World,
  open: Api.ConfiguratorSessionDetail,
  prompt: string,
): { events: TurnEvent[]; message: Api.ConfiguratorMessage } {
  const events: TurnEvent[] = [];
  const message: Api.ConfiguratorMessage = {
    id: newId(world),
    session_id: open.session.id,
    sequence: open.messages.length,
    author_kind: "configurator",
    author_id: null,
    body: "",
    tool_calls: [],
    diffs: [],
    action_cards: [],
    created_at: stamp(world),
  };
  for (const step of world.configure(prompt)) {
    if ("say" in step) {
      message.body += step.say;
      for (const text of step.say.match(/\S+\s*/g) ?? [])
        events.push({ event: "delta", data: { text } });
      continue;
    }
    if ("card" in step) {
      message.action_cards.push(step.card);
      events.push({ event: "action_card", data: step.card });
      continue;
    }
    const call = {
      id: `call-${newId(world)}`,
      name: step.tool,
      arguments: step.arguments,
      started_at: stamp(world),
    };
    events.push({ event: "tool_start", data: call });
    const { result, failed, diffs = [] } = step.does?.() ?? { result: null };
    const end = {
      status: failed ? ("failed" as const) : ("succeeded" as const),
      result,
      finished_at: stamp(world),
    };
    message.tool_calls.push({ ...call, ...end });
    events.push({ event: "tool_end", data: { id: call.id, ...end } });
    for (const diff of diffs) {
      const change = { ...diff, tool_call_id: call.id };
      message.diffs.push(change);
      events.push({ event: "diff", data: change });
    }
  }
  message.created_at = stamp(world);
  return { events: [...events, { event: "message", data: message }], message };
}

export const configuratorRoutes: Routes = {
  [`GET ${configurator}/status`]: (call) => {
    const open = asAdministrator(call);
    const available_engines = engines(open);
    return {
      ready: available_engines.length > 0,
      bootstrap_required: available_engines.length === 0,
      tenant_kind: open.tenant.kind,
      available_engines,
      default_engine: available_engines[0] ?? null,
    } satisfies Api.ConfiguratorStatus;
  },
  [`GET ${configurator}/sessions`]: (call) =>
    asAdministrator(call).registry.sessions.map(({ session }) => session),
  [`POST ${configurator}/sessions`]: (call) => {
    const { registry, tenant } = asAdministrator(call);
    const { title, selected_engine } = call.body as Api.NewConfiguratorSession;
    const at = stamp(call.world);
    const made: Api.ConfiguratorSessionDetail = {
      session: {
        id: newId(call.world),
        tenant_id: tenant.id,
        title: title ?? "",
        created_by: call.me,
        selected_engine: selected_engine ?? null,
        created_at: at,
        updated_at: at,
      },
      messages: [],
    };
    registry.sessions.push(made);
    return made;
  },
  [`GET ${session}`]: openSession,
  [`POST ${session}/messages`]: (call) => {
    const { world, me, body } = call;
    const open = openSession(call);
    const { prompt, selected_engine } = body as Api.NewConfiguratorMessage;
    if (engines(asAdministrator(call)).length === 0)
      refuse(409, "bootstrap_required");
    if (selected_engine) open.session.selected_engine = selected_engine;
    open.session.title ||= prompt.split("\n")[0].slice(0, 80);
    open.messages.push({
      id: newId(world),
      session_id: open.session.id,
      sequence: open.messages.length,
      author_kind: "person",
      author_id: me,
      body: prompt,
      tool_calls: [],
      diffs: [],
      action_cards: [],
      created_at: stamp(world),
    });
    const { events, message } = play(world, open, prompt);
    open.messages.push(message);
    open.session.updated_at = message.created_at;
    if (!world.streams || !wantsStream(call)) return open;
    const told = events.slice(0, world.breakTurnAfter ?? undefined);
    world.breakTurnAfter = null;
    return stream(told);
  },
};
