import { createServer } from "node:http";
import { randomBytes, randomUUID, createHash } from "node:crypto";
import { answer } from "../../../web/tests/workspace-server.ts";
import { desktopWorld } from "../scene.mjs";

const secret = () => randomBytes(32).toString("base64url");

/** Synthetic broker/API only. No Google account or deployment secrets are used. */
export const startFixture = async (sharedLabel) => {
  const world = desktopWorld(sharedLabel);
  const pending = new Map();
  const codes = new Map();
  const refresh = new Set();
  let access;
  let origin;
  const stats = {
    logins: 0,
    renewals: 0,
    revocations: 0,
    refreshRequests: 0,
    revokeRequests: 0,
    requests: [],
  };
  const server = createServer(async (req, res) => {
    const reply = (status, value, headers = {}, body) => {
      const requestOrigin = req.headers.origin;
      res.writeHead(status, {
        "Content-Type": "application/json",
        "Cache-Control": "no-store",
        ...(requestOrigin === "tauri://localhost" ||
        requestOrigin === "http://tauri.localhost"
          ? { "Access-Control-Allow-Origin": requestOrigin }
          : {}),
        "Access-Control-Allow-Headers": "authorization,content-type",
        "Access-Control-Allow-Methods":
          "GET,HEAD,POST,PUT,PATCH,DELETE,OPTIONS",
        ...headers,
      });
      res.end(status === 204 ? undefined : (body ?? JSON.stringify(value)));
    };
    try {
      const url = new URL(req.url, origin);
      if (req.method === "OPTIONS") return reply(204);
      if (url.pathname === "/_test/status")
        return reply(200, { ...stats, active: !!access });
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const bytes = Buffer.concat(chunks);
      if (req.method === "POST" && url.pathname.startsWith("/auth/desktop/")) {
        const input = JSON.parse(bytes.toString() || "{}");
        const tokens = (token) => {
          access = `aidash_desktop_${secret()}`;
          refresh.add(token);
          reply(200, {
            access_token: access,
            refresh_token: token,
            expires_in: 300,
          });
        };
        if (url.pathname === "/auth/desktop/start") {
          const id = randomUUID();
          pending.set(id, input);
          return reply(200, {
            authorization_url: `${origin}/auth/desktop/authorize?request=${id}`,
          });
        }
        if (url.pathname === "/auth/desktop/exchange") {
          const handoff = codes.get(input.code);
          codes.delete(input.code);
          if (
            !handoff ||
            handoff.state !== input.state ||
            handoff.redirect_uri !== input.redirect_uri ||
            handoff.code_challenge !==
              createHash("sha256").update(input.verifier).digest("base64url")
          ) {
            return reply(401, {});
          }
          stats.logins++;
          return tokens(`aidash_refresh_${secret()}`);
        }
        if (url.pathname === "/auth/desktop/refresh") {
          stats.refreshRequests++;
          if (!refresh.delete(input.refresh_token)) return reply(401, {});
          stats.renewals++;
          return tokens(input.next_token);
        }
        if (url.pathname === "/auth/desktop/revoke") {
          stats.revokeRequests++;
          if (!refresh.has(input.refresh_token)) return reply(401, {});
          stats.revocations++;
          refresh.clear();
          access = undefined;
          return reply(204);
        }
        return reply(404, {});
      }
      if (url.pathname === "/auth/config") {
        return reply(200, {
          enabled: true,
          provider: "google",
          desktop_protocol: 2,
        });
      }
      if (url.pathname === "/auth/desktop/authorize") {
        const id = url.searchParams.get("request");
        const handoff = pending.get(id);
        pending.delete(id);
        if (!handoff) return reply(400, {});
        const code = secret();
        codes.set(code, handoff);
        const callback = new URL(handoff.redirect_uri);
        callback.search = new URLSearchParams({ code, state: handoff.state });
        return reply(302, {}, { Location: callback.href });
      }
      const { authorization } = req.headers;
      const signedIn = !!access && authorization === `Bearer ${access}`;
      stats.requests.push({
        method: req.method,
        path: url.pathname,
        cookie: req.headers.cookie ?? null,
        // A credential that another server or an earlier login gave.
        foreign: !!authorization && !signedIn,
      });
      if (!signedIn) return reply(401, {});
      const served = answer(world, {
        method: req.method,
        url: url.pathname + url.search,
        headers: req.headers,
        bytes,
      });
      return reply(
        served.reply.status,
        undefined,
        served.reply.headers,
        served.reply.body,
      );
    } catch {
      // Never print requests: auth bodies and callback URLs contain credentials.
      reply(500, { error: "fixture request failed" });
    }
  });
  await new Promise((resolve, reject) => {
    server.once("error", reject);
    server.listen(0, "127.0.0.1", resolve);
  });
  origin = `http://127.0.0.1:${server.address().port}`;
  return {
    origin,
    stats,
    close: () =>
      new Promise((resolve) => {
        server.close(resolve);
        server.closeAllConnections();
      }),
  };
};
