/**
 * A server in memory that keeps the rules of the Tenant and Workspace APIs:
 * who may do what, which confirmations it needs, and which stale writes it
 * refuses. UI tests change the world directly to play the Agents' part.
 */
import { Refusal, Reply, type Routes, type Sent } from "./server/call.ts";
import { configuratorRoutes } from "./server/configurator.ts";
import { dutyRoutes } from "./server/duties.ts";
import { inboxRoutes } from "./server/inbox.ts";
import { libraryRoutes } from "./server/library.ts";
import { monitoringRoutes } from "./server/monitoring.ts";
import { registryRoutes } from "./server/registry.ts";
import { taskRoutes } from "./server/tasks.ts";
import { tenantRoutes } from "./server/tenants.ts";
import type { World } from "./server/world.ts";

export { stream, type Sent } from "./server/call.ts";
export * from "./server/world.ts";

const routes: Routes = {
  ...tenantRoutes,
  ...inboxRoutes,
  ...registryRoutes,
  ...configuratorRoutes,
  ...taskRoutes,
  ...monitoringRoutes,
  ...libraryRoutes,
  ...dutyRoutes,

  "GET /api/previews/availability": () => ({
    available: false,
    preview_domain: null,
  }),
  "GET /api/executions/:run/live-preview": () => ({
    live_preview: null,
    may_stop: true,
  }),

  "GET /auth/config": () => ({ enabled: true }),
  "POST /auth/oidc/start": () => ({
    authorization_url: "https://id.example.test/authorize",
  }),
  "POST /auth/activity": ({ world }) => {
    world.activity++;
  },
  "POST /auth/logout": ({ world }) => {
    world.session = null;
  },
  "POST /auth/logout-all": ({ world }) => {
    world.session = null;
  },
};
const patterns = Object.keys(routes).map((route) => ({
  route,
  pattern: new RegExp(`^${route.replace(/:(\w+)/g, "(?<$1>[^/]+)")}$`),
}));

/** What the server answers, and the route it answered on. */
export const answer = (
  world: World,
  sent: Sent,
): { route: string; reply: Reply } => {
  const { pathname, searchParams } = new URL(sent.url, "http://server.test");
  const asked = `${sent.method} ${pathname}`;
  const json = (status: number, value: unknown) =>
    new Reply(
      status,
      { "content-type": "application/json" },
      JSON.stringify(value),
    );
  const matched = patterns
    .map(({ route, pattern }) => ({ route, match: pattern.exec(asked) }))
    .find(({ match }) => match);
  if (!matched) {
    world.unknown.push(asked);
    return { route: asked, reply: json(404, { error: "NO_SUCH_ROUTE" }) };
  }
  const { route, match } = matched;
  const plain = sent.headers["content-type"] === "application/json";
  const body: unknown =
    plain && sent.bytes ? JSON.parse(sent.bytes.toString()) : undefined;
  if (sent.method === "GET")
    world.reads.set(route, (world.reads.get(route) ?? 0) + 1);
  else if (route !== "POST /auth/activity")
    world.requests.push({ route, body });
  if (!world.session && pathname.startsWith("/api/"))
    return { route, reply: json(401, { error: "UNAUTHENTICATED" }) };
  if (world.failing.has(route))
    return { route, reply: json(503, { error: "UNAVAILABLE" }) };
  try {
    const result = routes[route]({
      world,
      sent,
      me: world.session?.identity_id ?? "",
      params: Object.fromEntries(
        Object.entries(match?.groups ?? {}).map(([name, value]) => [
          name,
          decodeURIComponent(value),
        ]),
      ),
      query: searchParams,
      body,
    });
    if (result instanceof Reply) return { route, reply: result };
    return {
      route,
      reply: result === undefined ? new Reply(204) : json(200, result),
    };
  } catch (error) {
    if (!(error instanceof Refusal)) throw error;
    return {
      route,
      reply: json(error.status, { error: error.message, ...error.detail }),
    };
  }
};
