import {
  queryOptions,
  skipToken,
  useMutation,
  useMutationState,
  useQuery,
  useQueryClient,
  type Mutation,
  type QueryClient,
} from "@tanstack/react-query";
import { useEffect, useEffectEvent, useState } from "react";
import { api } from "../api/client";
import { isEventStream, readEvents } from "../api/event-stream";
import { queries, refreshRegistry, tenantKey } from "../api/queries";
import type {
  AgentEngine,
  ConfiguratorDiff,
  ConfiguratorMessage,
  ConfiguratorSessionDetail,
} from "../api/types";
import { useTenant } from "../tenants/context";
import { useKept } from "../use-kept";
import { useNow } from "../use-now";
import {
  currentEngine,
  hasPromptAfter,
  lastSequence,
  orderSessions,
  registryKindOf,
  waitingSince,
} from "./model";
import {
  beginTurn,
  continueTurn,
  hasAnswerAfter,
  turnEvent,
  type LiveTurn,
} from "./turn";

/** What the address names while a new conversation has not begun yet. */
export const NEW = "new";

/** How often a session is read while only it can tell what happens. */
const TURN_POLL_MS = 1_000;
const SETUP_POLL_MS = 3_000;
const nothing: ConfiguratorMessage[] = [];

type Turn = {
  session: string;
  prompt: string;
  engine: AgentEngine | undefined;
  /** The newest message there was when the prompt went out. */
  after: number;
};
const engineChoice = (engine: AgentEngine | undefined) =>
  engine ? { selected_engine: engine } : {};

/** What the stream of a session's newest turn has told; nobody reads it again. */
export const liveTurn = (tenant: string, session: string) =>
  queryOptions<LiveTurn>({
    queryKey: [...tenantKey(tenant), "configurator", "live", session],
    queryFn: skipToken,
  });

/** Lets the screen beside the panel show a change while the turn goes on. */
function showChange(
  client: QueryClient,
  tenant: string,
  { target_kind }: ConfiguratorDiff,
): void {
  const kind = registryKindOf(target_kind);
  if (kind) void refreshRegistry(client, tenant, kind);
  else if (target_kind === "workspace")
    void client.invalidateQueries(queries.workspaces());
  else if (target_kind === "budget") {
    void client.invalidateQueries(queries.tenants());
    void client.invalidateQueries(queries.tenant(tenant));
  }
}

/**
 * One session with the Tenant Configurator. A turn tells what it does while it
 * runs; where the server cannot stream, the session is read instead. A turn
 * goes on when the panel closes, and the next panel finds it again.
 */
export function useConfiguratorSession(
  /** The session in the address, or one of the words for another one. */
  wanted: string,
  open: (session: string) => void,
) {
  const client = useQueryClient();
  const { tenant } = useTenant();
  const now = useNow(30_000);
  const status = useQuery({
    ...queries.configuratorStatus(tenant.id),
    refetchInterval: ({ state }) =>
      state.data && !state.data.ready ? SETUP_POLL_MS : false,
  });
  const sessions = useQuery(queries.configuratorSessions(tenant.id));
  const draft = useKept<string>(
    [...tenantKey(tenant.id), "configurator", "draft"],
    "",
  );
  /** Hands a prompt back that went nowhere, unless there is a newer one. */
  const restore = (prompt: string) => draft.write(draft.read() || prompt);
  const [picked, setPicked] = useState<AgentEngine>();

  const known = sessions.data;
  // A session of another Tenant, or one that is gone, gives way to the latest.
  const session =
    known?.some(({ id }) => id === wanted) || wanted === NEW
      ? wanted
      : known && (orderSessions(known)[0]?.id ?? NEW);
  const stored = session === NEW ? undefined : session;
  const settle = useEffectEvent((found: string) => open(found));
  useEffect(() => {
    if (session !== undefined && session !== wanted) settle(session);
  }, [session, wanted]);

  const turnKey = [...tenantKey(tenant.id), "configurator", "turn"];
  const turn = useMutationState({
    filters: { mutationKey: turnKey },
    select: ({
      state,
    }: Mutation<ConfiguratorSessionDetail | null, Error, Turn, unknown>) =>
      state,
  })
    .filter(({ variables }) => variables?.session === stored)
    .at(-1);
  const sending = turn?.status === "pending";
  const told = useQuery(liveTurn(tenant.id, stored ?? "")).data;
  const streams = told !== undefined && told.after === turn?.variables?.after;

  const detail = useQuery({
    ...queries.configuratorSession(tenant.id, stored ?? ""),
    enabled: stored !== undefined,
    refetchInterval: ({ state }) =>
      sending
        ? !streams && TURN_POLL_MS
        : waitingSince(state.data?.messages ?? nothing, Date.now()) !== null &&
          TURN_POLL_MS,
  });
  const messages = detail.data?.messages ?? nothing;
  const live = told && !hasAnswerAfter(messages, told.after) ? told : null;

  const say = useMutation({
    mutationKey: turnKey,
    mutationFn: async ({
      session,
      prompt,
      engine,
      after,
    }: Turn): Promise<ConfiguratorSessionDetail | null> => {
      const response = await api.configurator.say(tenant.id, session, {
        prompt,
        ...engineChoice(engine),
      });
      if (!isEventStream(response))
        return (await response.json()) as ConfiguratorSessionDetail;
      const { queryKey } = liveTurn(tenant.id, session);
      let turn = beginTurn(prompt, after);
      client.setQueryData(queryKey, turn);
      for await (const event of readEvents(response)) {
        const next = turnEvent(event);
        if (!next) continue;
        turn = continueTurn(turn, next);
        client.setQueryData(queryKey, turn);
        if (next.event === "diff") showChange(client, tenant.id, next.data);
      }
      if (!turn.complete) throw new Error("The stream ended before its answer");
      // Read before the turn counts as over, so that nothing on the screen
      // goes away and comes back. Without it, the stream's own words stay.
      await client
        .fetchQuery({
          ...queries.configuratorSession(tenant.id, session),
          staleTime: 0,
        })
        .catch(() => {});
      return null;
    },
    onSuccess: async (answer, { session }) => {
      if (!answer) return;
      const { queryKey } = queries.configuratorSession(tenant.id, session);
      // A read that began during the turn must not bring its middle back.
      await client.cancelQueries({ queryKey });
      client.setQueryData(queryKey, answer);
    },
    onError: async (_error, { session, prompt, after }) => {
      // A server that began to answer has the prompt.
      if (
        client.getQueryData(liveTurn(tenant.id, session).queryKey)?.after ===
        after
      )
        return;
      // Without an answer only the session can tell whether it arrived.
      const stored = await client
        .fetchQuery({
          ...queries.configuratorSession(tenant.id, session),
          staleTime: 0,
        })
        .catch(() => null);
      if (!stored || !hasPromptAfter(stored.messages, after)) restore(prompt);
    },
    // A turn can change whatever the page around it shows.
    onSettled: () => void client.invalidateQueries(),
  });
  const start = useMutation({
    mutationFn: ({ engine }: Pick<Turn, "prompt" | "engine">) =>
      api.configurator.start(tenant.id, engineChoice(engine)),
    onSuccess: (created, { prompt, engine }) => {
      const { session, messages } = created;
      client.setQueryData(
        queries.configuratorSession(tenant.id, session.id).queryKey,
        created,
      );
      client.setQueryData(
        queries.configuratorSessions(tenant.id).queryKey,
        (known) => [session, ...(known ?? [])],
      );
      say.mutate({
        session: session.id,
        prompt,
        engine,
        after: lastSequence(messages),
      });
    },
    onError: (_error, { prompt }) => restore(prompt),
  });

  const waiting = waitingSince(messages, now);
  const since = start.isPending
    ? start.submittedAt
    : sending
      ? turn.submittedAt
      : waiting;
  const sent = sending ? turn.variables : live;
  const arrived =
    turn?.variables !== undefined &&
    (streams || hasPromptAfter(messages, turn.variables.after));
  const ready = status.data?.ready === true;
  return {
    status,
    sessions,
    detail,
    messages,
    /** What a running turn has done, until the session tells it. */
    live,
    /** The open session, or `NEW`; `undefined` until the list is read. */
    session,
    choose: (next: string) => {
      open(next);
      setPicked(undefined);
      start.reset();
    },
    engine: status.data
      ? currentEngine(
          status.data,
          picked ?? detail.data?.session.selected_engine,
        )
      : null,
    pickEngine: setPicked,
    draft: draft.value,
    setDraft: draft.write,
    ready,
    /** Since when the Configurator works, or `null` while it is idle. */
    since,
    /** A prompt on its way that the session does not show yet. */
    unsent: start.isPending
      ? start.variables.prompt
      : sent && !hasPromptAfter(messages, sent.after)
        ? sent.prompt
        : null,
    /** Why the last prompt has no answer. */
    failure: start.isError
      ? { kind: "refused" as const, error: start.error }
      : turn?.status !== "error"
        ? null
        : !arrived
          ? { kind: "refused" as const, error: turn.error }
          : live !== null || waiting !== null
            ? { kind: "cut_off" as const }
            : null,
    send: (prompt: string) => {
      const text = prompt.trim();
      if (!text || !ready || session === undefined || since !== null) return;
      draft.write("");
      if (stored === undefined)
        start.mutate(
          { prompt: text, engine: picked },
          { onSuccess: ({ session }) => open(session.id) },
        );
      else
        say.mutate({
          session: stored,
          prompt: text,
          engine: picked,
          after: lastSequence(messages),
        });
    },
  };
}
export type ConfiguratorSessionState = ReturnType<
  typeof useConfiguratorSession
>;
