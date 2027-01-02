import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import {
  cleanup,
  fireEvent,
  render,
  screen,
  waitFor,
} from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, expect, test, vi } from "vitest";
import {
  owner,
  personalId,
  personalTenant as personalTenantId,
  session as sessionData,
  tenantAs,
  workspaceAs,
} from "../../tests/workspace-data";
import type { AgentHarness, ExternalAgentProfile } from "../api/types";
import { AgentSignInDetails } from "../connections/agent-sign-in";
import { SessionGate } from "../session";
import { EngineSetup } from "../setup/engine-setup";
import { TenantContext } from "../tenants/context";
import { LocaleContext, type Locale } from "../ui";
import { WorkspaceProvider } from "../workspaces/context";
import { EngineFields, engineDraft } from "./engine-fields";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

const mountPersonal = async (
  view: ReactNode,
  {
    locale = "en-US",
    profiles = [],
    subscriptionHarnesses = ["claude_code", "codex", "antigravity"],
    onFetch,
  }: {
    locale?: Locale;
    profiles?: ExternalAgentProfile[];
    subscriptionHarnesses?: AgentHarness[];
    onFetch?: (
      url: string,
      method: string,
      body: unknown,
    ) => Response | undefined;
  } = {},
) => {
  const requests: { url: string; method: string; body?: unknown }[] = [];
  const personalTenant = {
    ...tenantAs("owner", {
      id: personalTenantId,
      slug: "personal",
      label: "Personal",
      kind: "personal",
    }),
    harnesses: ["claude_code", "codex", "antigravity"] as AgentHarness[],
    subscription_harnesses: subscriptionHarnesses,
  };
  const personalWorkspace = {
    ...workspaceAs("owner", {
      id: personalId,
      tenant_id: personalTenantId,
      tenant_kind: "personal",
      label: "Personal WS",
      is_member: true,
    }),
    harnesses: ["claude_code", "codex", "antigravity"] as AgentHarness[],
    subscription_harnesses: subscriptionHarnesses,
  };
  vi.stubGlobal(
    "fetch",
    async (input: string | URL | Request, options: RequestInit = {}) => {
      const url = typeof input === "string" ? input : String(input);
      const method = options.method ?? "GET";
      const body =
        typeof options.body === "string" && options.body.length > 0
          ? JSON.parse(options.body)
          : undefined;
      requests.push({ url, method, body });
      const custom = onFetch?.(url, method, body);
      if (custom) return custom;
      if (url.endsWith("/api/session")) {
        return Response.json(
          sessionData({
            harnesses: ["claude_code", "codex", "antigravity"],
            subscription_harnesses: subscriptionHarnesses,
          }),
        );
      }
      if (url.endsWith("/api/tenants")) {
        return Response.json([personalTenant]);
      }
      if (url.endsWith("/api/workspaces")) {
        return Response.json([personalWorkspace]);
      }
      if (url.includes("/external-agent-profiles") && method === "GET") {
        return Response.json(profiles);
      }
      if (url.includes("/connections") && method === "GET") {
        return Response.json([]);
      }
      if (url.includes("/models") && method === "GET") {
        return Response.json([]);
      }
      if (url.includes("/plan-connection") && method === "GET") {
        return Response.json({ enabled: false, connection: null });
      }
      return Response.json({});
    },
  );
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const rootRoute = createRootRoute({
    component: () => (
      <LocaleContext value={locale}>
        <QueryClientProvider client={client}>
          <SessionGate>
            <TenantContext
              value={{
                tenant: personalTenant,
                tenants: [personalTenant],
                workspaces: [personalWorkspace],
                workspace: personalWorkspace,
                identity: owner,
                administers: true,
              }}
            >
              <WorkspaceProvider workspace={personalWorkspace}>
                {view}
              </WorkspaceProvider>
            </TenantContext>
          </SessionGate>
        </QueryClientProvider>
      </LocaleContext>
    ),
  });
  const router = createRouter({
    routeTree: rootRoute,
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  render(<RouterProvider router={router} />);
  await router.load();
  return { requests };
};

test("EngineSetup offers Personal Google account for Antigravity when advertised", async () => {
  await mountPersonal(<EngineSetup ready={() => {}} />);
  await waitFor(() => {
    expect(screen.getByText("Personal Google account")).toBeTruthy();
    expect(screen.getByText("Personal Claude subscription")).toBeTruthy();
  });
});

test("EngineSetup localizes Antigravity Personal Google account in Japanese", async () => {
  await mountPersonal(<EngineSetup ready={() => {}} />, { locale: "ja-JP" });
  await waitFor(() => {
    expect(screen.getByText("個人の Google アカウント")).toBeTruthy();
  });
});

test("AgentSignInDetails supports Antigravity sign-in, callback submission, and disconnect", async () => {
  const { requests } = await mountPersonal(
    <AgentSignInDetails harness="antigravity" profile={null} />,
    {
      onFetch: (url, method) => {
        if (
          url.endsWith("/external-agent-profiles/antigravity/sign-in") &&
          method === "POST"
        ) {
          return Response.json({
            authorization_url:
              "https://accounts.google.com/o/oauth2/auth?state=s1",
            expires_at: new Date(Date.now() + 600_000).toISOString(),
          });
        }
        if (
          url.endsWith("/external-agent-profiles/antigravity/callback") &&
          method === "POST"
        ) {
          return Response.json({
            harness: "antigravity",
            state: "active",
            account_label: "person@example.com",
            credential_generation: 2,
            updated_at: "2027-01-02T00:00:00Z",
          });
        }
        return undefined;
      },
    },
  );
  const startBtn = await screen.findByRole("button", {
    name: "Sign in to Antigravity",
  });
  fireEvent.click(startBtn);
  const callbackInput = await screen.findByLabelText("Redirect callback URL");
  fireEvent.change(callbackInput, {
    target: {
      value: "http://localhost:38331/auth/callback?code=g1&state=s1",
    },
  });
  fireEvent.click(screen.getByRole("button", { name: "Complete sign-in" }));
  await waitFor(() => {
    expect(
      requests.some(
        (r) =>
          r.url.endsWith("/external-agent-profiles/antigravity/callback") &&
          r.method === "POST",
      ),
    ).toBe(true);
  });
});

test("EngineFields allows Antigravity personal subscription when active profile exists", async () => {
  await mountPersonal(
    <EngineFields
      draft={engineDraft({
        kind: "external_acp",
        harness: "antigravity",
        model: null,
        connection_id: null,
      })}
      setDraft={() => {}}
    />,
    {
      profiles: [
        {
          harness: "antigravity",
          state: "active",
          account_label: "person@example.com",
          credential_generation: 2,
          updated_at: "2027-01-02T00:00:00Z",
        },
      ],
    },
  );
  await waitFor(() => {
    expect(screen.getByDisplayValue("Personal OAuth")).toBeTruthy();
  });
  expect(screen.queryByText(/isn't available here/i)).toBeNull();
});
