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

/** The best model of each account, in the order in which they are asked. */
const accounts = [
  ["anthropic", "Claude Opus 5.6"],
  ["google", "Gemini 4 Neon"],
  ["openai", "GPT-6.3 Astra"],
  ["openrouter", "Claude Opus 5.6"],
] as const satisfies readonly (readonly [Api.ConfiguratorPayer, string])[];
/** Everybody who could pay for an answer now, the first one first. */
const engines = ({ registry, tenant }: InTenant): Api.ConfiguratorEngine[] => {
  const { lent, model_id, accepts_accounts } = registry.configurator;
  if (!accepts_accounts)
    return lent ? [{ label: lent, payer: "deployment" }] : [];
  const set = registry.models.find(({ id }) => id === model_id);
  const plan = tenant.kind === "personal" && registry.plan?.state === "active";
  return [
    ...(lent ? [{ label: lent, payer: "deployment" as const }] : []),
    ...(set ? [{ label: set.label, payer: "tenant" as const }] : []),
    ...(plan
      ? [{ label: "GPT-6.3 Astra", payer: "chatgpt_plan" as const }]
      : []),
    ...accounts.flatMap(([payer, label]) =>
      registry.connections.some(
        ({ provider, state, operations, workspace_scope }) =>
          provider === payer &&
          state === "active" &&
          operations.includes("inference") &&
          workspace_scope.kind === "all",
      )
        ? [{ label, payer }]
        : [],
    ),
  ];
};
const status = (open: InTenant): Api.ConfiguratorStatus => {
  const [engine = null] = engines(open);
  return {
    ready: engine !== null,
    accepts_accounts: open.registry.configurator.accepts_accounts,
    tenant_kind: open.tenant.kind,
    engine,
    deployment_model: open.registry.configurator.lent,
    tenant_model_id: open.registry.configurator.model_id,
  };
};

const openSession = (call: Call) =>
  found(
    asAdministrator(call).registry.sessions.find(
      (entry) => entry.session.id === call.params.session,
    ),
  );
type TurnEvent = { event: string; data: unknown };

/** Plays one turn: what it does to the world, and what it tells meanwhile. */
const play = (
  world: World,
  open: Api.ConfiguratorSessionDetail,
  prompt: string,
  engine: Api.ConfiguratorEngine,
): { events: TurnEvent[]; message: Api.ConfiguratorMessage } => {
  const events: TurnEvent[] = [];
  const message: Api.ConfiguratorMessage = {
    id: newId(world),
    session_id: open.session.id,
    sequence: open.messages.length,
    author_kind: "configurator",
    author_id: open.session.created_by,
    engine,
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
};

export const configuratorRoutes: Routes = {
  [`GET ${configurator}/status`]: (call) => status(asAdministrator(call)),
  [`PUT ${configurator}/model`]: (call) => {
    const open = asAdministrator(call);
    const { model_id } = call.body as Api.ConfiguratorModelChoice;
    if (model_id !== null)
      found(open.registry.models.find(({ id }) => id === model_id));
    open.registry.configurator.model_id = model_id;
    return status(open);
  },
  [`GET ${configurator}/sessions`]: (call) =>
    asAdministrator(call).registry.sessions.map(({ session }) => session),
  [`POST ${configurator}/sessions`]: (call) => {
    const { registry, tenant } = asAdministrator(call);
    const { title } = call.body as Api.NewConfiguratorSession;
    const at = stamp(call.world);
    const made: Api.ConfiguratorSessionDetail = {
      session: {
        id: newId(call.world),
        tenant_id: tenant.id,
        title: title ?? "",
        created_by: call.me,
        approved_payers: [],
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
    const said = body as Api.NewConfiguratorMessage;
    const able = engines(asAdministrator(call));
    const write = (author_kind: "person" | "system", body: string) =>
      open.messages.push({
        id: newId(world),
        session_id: open.session.id,
        sequence: open.messages.length,
        author_kind,
        author_id: me,
        engine: null,
        body,
        tool_calls: [],
        diffs: [],
        action_cards: [],
        created_at: stamp(world),
      });
    let engine: Api.ConfiguratorEngine | undefined;
    if ("approve" in said) {
      const asks = open.messages
        .at(-1)
        ?.action_cards.some(
          (card) =>
            card.kind === "approve_payer" && card.to.payer === said.approve,
        );
      engine = able.find(({ payer }) => asks && payer === said.approve);
      if (!engine) refuse(409, "NOTHING_TO_APPROVE");
      open.session.approved_payers.push(said.approve);
      write("system", `Approved: ${said.approve} pays from here.`);
    } else {
      [engine] = able;
      if (!engine) refuse(409, "NOTHING_CAN_ANSWER");
      open.session.title ||= said.prompt.split("\n")[0].slice(0, 80);
      write("person", said.prompt);
    }
    const prompt = open.messages
      .filter(({ author_kind }) => author_kind === "person")
      .at(-1)!.body;
    const { events, message } = play(world, open, prompt, engine);
    open.messages.push(message);
    open.session.updated_at = message.created_at;
    if (!world.streams || !wantsStream(call)) return open;
    const told = events.slice(0, world.breakTurnAfter ?? undefined);
    world.breakTurnAfter = null;
    return stream(told);
  },
};
