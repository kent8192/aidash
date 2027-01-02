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
  sharedId,
  sharedTenant,
  tenantAs,
  uuid,
  workspaceAs,
} from "../../tests/workspace-data";
import { BaseImageField } from "../agents/base-image";
import type {
  DependencyPolicyView,
  ImageInspection,
  RunEnvironmentStatus,
  SelectableImage,
  TenantImage,
} from "../api/types";
import { EnvironmentRows } from "../monitoring/environments";
import { TenantContext } from "../tenants/context";
import { DependencyPolicySection } from "../tenants/dependency-policy-section";
import { LocaleContext, type Locale } from "../ui";
import { WorkspaceProvider } from "../workspaces/context";
import { ImageDetails } from "./image-details";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

const mountInTenant = async (
  view: ReactNode,
  {
    locale = "en-US",
    policy,
    inspection,
  }: {
    locale?: Locale;
    policy?: DependencyPolicyView;
    inspection?: ImageInspection;
  } = {},
) => {
  const requests: { url: string; method: string; body?: unknown }[] = [];
  vi.stubGlobal(
    "fetch",
    async (input: string | URL | Request, options: RequestInit = {}) => {
      const url = typeof input === "string" ? input : String(input);
      const method = options.method ?? "GET";
      const body =
        typeof options.body === "string" ? JSON.parse(options.body) : undefined;
      requests.push({ url, method, body });
      if (url.endsWith("/dependency-policy") && method === "GET" && policy) {
        return Response.json(policy);
      }
      if (url.endsWith("/inspection") && inspection) {
        return Response.json(inspection);
      }
      if (url.endsWith("/approval") && method === "PUT") {
        return Response.json({
          workspace_id: sharedId,
          image_id: uuid(900),
          digest: `sha256:${"a".repeat(64)}`,
          approved_by: uuid(1),
          acknowledged: ["CVE-2025-1111"],
          approved_at: "2026-05-01T00:00:00Z",
        });
      }
      return Response.json([]);
    },
  );
  const client = new QueryClient({
    defaultOptions: { queries: { retry: false } },
  });
  const tenant = tenantAs("owner");
  const ws = workspaceAs("owner", { is_member: true });
  const rootRoute = createRootRoute({
    component: () => (
      <LocaleContext value={locale}>
        <QueryClientProvider client={client}>
          <TenantContext
            value={{
              tenant,
              tenants: [tenant],
              workspaces: [ws],
              workspace: ws,
              identity: owner,
              administers: true,
            }}
          >
            <WorkspaceProvider workspace={ws}>{view}</WorkspaceProvider>
          </TenantContext>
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

test("BaseImageField offers official variants and approved custom images for all engines", async () => {
  const selectable: SelectableImage[] = [
    {
      kind: "official",
      choice: "base",
      id: null,
      name: "Base",
      digest: `sha256:${"a".repeat(64)}`,
      architectures: ["amd64", "arm64"],
      has_python: true,
      finding_count: 0,
    },
    {
      kind: "custom",
      choice: "custom/rust-tools",
      id: uuid(900),
      name: "rust-tools",
      digest: `sha256:${"b".repeat(64)}`,
      architectures: ["amd64"],
      has_python: false,
      finding_count: 0,
    },
  ];
  await mountInTenant(
    <BaseImageField override images={selectable} value="custom/rust-tools" />,
  );
  const select = screen.getByRole("combobox", {
    name: "Base image",
  }) as HTMLSelectElement;
  expect(select.value).toBe("custom/rust-tools");
  const optionTexts = Array.from(select.options).map((o) => o.text);
  expect(optionTexts).toContain("Base");
  expect(
    optionTexts.some(
      (t) => t.includes("rust-tools") && t.includes("no Python"),
    ),
  ).toBe(true);
});

test("DependencyPolicySection displays Deployment mandatory badges and tunnel warning", async () => {
  const policy: DependencyPolicyView = {
    revision: 2,
    deployment: {
      inspect_before_install: false,
      require_known_licenses: true,
      allowed_sources: ["https://pypi.org"],
      banned_licenses: ["AGPL-3.0-only"],
      banned_packages: [],
      blocked_advisories: [],
      mandatory: [{ kind: "license", id: "AGPL-3.0-only" }],
      custom_images: true,
    },
    tenant: {
      inspect_before_install: true,
      require_known_licenses: true,
      allowed_sources: null,
      banned_licenses: [],
      banned_packages: [],
      blocked_advisories: [],
    },
    effective: {
      inspect_before_install: true,
      require_known_licenses: true,
      allowed_sources: ["https://pypi.org"],
      banned_licenses: ["AGPL-3.0-only"],
      banned_packages: [],
      blocked_advisories: [],
    },
    mandatory: ["license:AGPL-3.0-only"],
    exceptions: [],
  };

  await mountInTenant(<DependencyPolicySection />, { policy });
  await waitFor(() => {
    expect(screen.getByText("Mandatory")).toBeTruthy();
  });
  expect(screen.getByText("License: AGPL-3.0-only")).toBeTruthy();
  expect(
    screen.getByText(/blocks direct opaque CONNECT tunnels/i),
  ).toBeTruthy();
});

test("ImageDetails requires acknowledging High findings before approving a digest", async () => {
  const digest = `sha256:${"a".repeat(64)}`;
  const image: TenantImage = {
    id: uuid(900),
    name: "python-ml",
    reference: "ghcr.io/org/python-ml:1.0",
    connection_id: null,
    username: null,
    digest,
    stored_reference: `registry.internal/${sharedTenant}/${uuid(900)}@${digest}`,
    platforms: [
      {
        os: "linux",
        architecture: "amd64",
        digest,
        layer_digests: [],
        size_bytes: 1024,
        has_python: true,
      },
    ],
    size_bytes: 1024,
    is_public: true,
    status: "ready",
    status_reason: null,
    decision: "approval_required",
    high_ids: ["CVE-2025-1111"],
    findings: [],
    evaluated_at: "2026-05-01T00:00:00Z",
    valid_until: "2026-05-02T00:00:00Z",
    withdrawal: null,
    approvals: [],
    registered_by: uuid(1),
    created_at: "2026-05-01T00:00:00Z",
    last_used_at: null,
    removed_at: null,
  };
  const inspection: ImageInspection = {
    image_id: image.id,
    digest,
    is_public: true,
    advisories_version: "2026-05-01",
    rules_version: "1.0",
    scan_verdict: "clean",
    matched_at: "2026-05-01T00:00:00Z",
    scanned_at: "2026-05-01T00:00:00Z",
    advisories: null,
    rules: null,
    platforms: [],
    decision: "approval_required",
    findings: [
      {
        component: "openssl",
        version: "3.0.0",
        id: "CVE-2025-1111",
        severity: "high",
        origin: "builtin",
        decision: "approval_required",
        reason: {
          kind: "advisory_severity",
          id: "CVE-2025-1111",
          severity: "high",
        },
      },
    ],
    high_ids: ["CVE-2025-1111"],
    evaluated_at: "2026-05-01T00:00:00Z",
    valid_until: "2026-05-02T00:00:00Z",
  };

  const { requests } = await mountInTenant(<ImageDetails image={image} />, {
    inspection,
  });

  fireEvent.click(
    screen.getByRole("button", { name: "Approve for Workspace" }),
  );
  const submit = screen.getByRole("button", {
    name: "Approve digest",
  }) as HTMLButtonElement;
  expect(submit.disabled).toBe(true);

  fireEvent.click(screen.getByRole("checkbox", { name: "CVE-2025-1111" }));
  expect(submit.disabled).toBe(false);

  fireEvent.click(submit);
  await waitFor(() => {
    expect(
      requests.some(
        (r) =>
          r.method === "PUT" &&
          r.url.includes(
            `/api/workspaces/${sharedId}/images/${image.id}/approval`,
          ),
      ),
    ).toBe(true);
  });
});

test("EnvironmentRows renders base image malware standing and Scratch Space notice", async () => {
  const env: RunEnvironmentStatus = {
    run: {
      task_id: uuid(10),
      task_title: "Audit",
      run_id: uuid(11),
      agent_id: "analyst",
    },
    base_image: {
      name: "custom/python-ml",
      digest: `sha256:${"c".repeat(64)}`,
      standing: "malware",
      replaced_reason: null,
    },
    pod: { state: "gone", replacements: 0 },
    os_packages: { installed: 0, upgraded: 0, removed: 0, recent: [] },
    storage: { used_bytes: 0, quota_bytes: 1024 },
    save: { state: "saved" },
    recovery: { status: "none", gap: false, rebuild_needed: false },
  };
  await mountInTenant(<EnvironmentRows environments={[env]} />);
  expect(screen.getByText("Malware detected")).toBeTruthy();
  expect(screen.getByText(/Scratch Space may also be affected/i)).toBeTruthy();
});
