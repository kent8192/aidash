import { expect, test, type Page } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
import { fixture, setup } from "./collaboration-fixture";
import {
  builtInApprovalDecider,
  defaultNode,
  defaultExecutionSettings,
  emptyOrgChart,
  routeTenantActions,
} from "./registry-fixture";

const access = { kind: "subject", tenant: "alpha", subject: "alice" };
// A `policy.read` holder's Trust page also loads the Data Protection Level.
const dataProtectionPolicy = {
  level: "no_training",
  forbid_plan_connections: false,
  forbid_keyless_endpoints: false,
};
const dataProtection = {
  policy: dataProtectionPolicy,
  effective: dataProtectionPolicy,
  deployment_forbids_plan_connections: false,
  deployment_floor: "no_restriction",
};
const dataProtectionImpact = {
  effective: dataProtectionPolicy,
  agents: [],
  catalog_approvals: [],
  destinations: [],
};
const mapping = (
  id: string,
  identity: string,
  subject: string,
  own: { identity?: boolean; subject?: boolean; enabled?: boolean } = {},
) => ({
  id,
  identity: {
    id: identity,
    verified_email: `${identity}@example.test`,
    display_name: identity,
  },
  subject,
  enabled: own.enabled ?? true,
  revision: 1,
  groups: [],
  own_identity: own.identity ?? false,
  own_subject: own.subject ?? false,
});

test("a Tenant Administrator is not offered controls the server marks as its own", async ({
  page,
}) => {
  // The fixture session acts through `fixture-mapping` as `alice`, which is
  // on another page; only the server knows which rows here are its own.
  await installBearerDashboard(page, "fixture", {
    tenant: "alpha",
    name: "alice",
  });
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  await page.route("**/api/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({ json: { access, node_id: "aidash://test" } });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    if (path === "/api/tenants/alpha/approval-decider")
      return route.fulfill({ json: builtInApprovalDecider });
    if (path === "/api/tenants/alpha/execution-settings")
      return route.fulfill({ json: defaultExecutionSettings });
    if (path === "/api/tenants/alpha/administration")
      return route.fulfill({
        json: {
          tenant: "alpha",
          actions: [
            "registration.read",
            "invitation.create",
            "registration.reject",
            "mapping.read",
            "mapping.disable",
            "subject.group.update",
          ],
          assignable_groups: ["members"],
          policy_revision: 3,
        },
      });
    if (path === "/api/tenants/alpha/invitation-approvals")
      return route.fulfill({
        json: [
          {
            id: "join-1",
            identity: {
              display_name: "Guest One",
              verified_email: "guest@example.com",
            },
            subject: "guest-1",
            occurred_at: "2026-11-11T00:00:00Z",
          },
        ],
      });
    if (path === "/api/tenants/alpha/registrations")
      return route.fulfill({ json: [] });
    if (path === "/api/tenants/alpha/mappings")
      return route.fulfill({
        json: [
          // A disabled historical Mapping of the caller's External Identity.
          mapping("alice-old-mapping", "identity-alice", "alice-old", {
            identity: true,
            subject: true,
            enabled: false,
          }),
          mapping("alice-ops-mapping", "identity-alice", "alice-ops", {
            identity: true,
            subject: true,
          }),
          // Another person mapped to a subject the caller acts as.
          mapping("shared-mapping", "identity-bob", "shared", {
            subject: true,
          }),
          mapping("carol-mapping", "identity-carol", "carol"),
        ],
      });
    if (path === "/api/tenants/alpha/org-chart")
      return route.fulfill({ json: emptyOrgChart });
    return route.fulfill({ json: [] });
  });
  // `/authorization` would reach Vite's `/auth` proxy instead of the dashboard.
  await page.goto("/trust?view=authorization");
  const members = page.locator("li").filter({ hasText: "→" });
  const row = (subject: string) =>
    members.filter({
      has: page.locator("span.font-mono", {
        hasText: new RegExp(`^${subject}$`),
      }),
    });
  const disable = (subject: string) =>
    row(subject).getByRole("button", { name: "Disable", exact: true });
  await expect(row("carol")).toHaveCount(1);
  await expect(disable("carol")).toBeVisible();
  await expect(row("carol").getByRole("checkbox")).toHaveCount(1);
  await expect(disable("shared")).toBeVisible();
  await expect(row("shared").getByRole("checkbox")).toHaveCount(0);
  for (const own of ["alice-old", "alice-ops"]) {
    await expect(row(own)).toHaveCount(1);
    await expect(disable(own)).toHaveCount(0);
    await expect(row(own).getByRole("checkbox")).toHaveCount(0);
  }
  await expect(
    page.getByRole("checkbox", { name: "Join directly" }),
  ).toBeDisabled();
  await expect(
    page.getByRole("checkbox", { name: "Join directly" }),
  ).not.toBeChecked();
  await page
    .getByRole("button", { name: "Notifications", exact: true })
    .click();
  await expect(
    page.getByText("Guest One joined through an invitation"),
  ).toBeVisible();
});

test("an approval submits only the proposed groups that are still assignable", async ({
  page,
}) => {
  await installBearerDashboard(page, "fixture", {
    tenant: "alpha",
    name: "alice",
  });
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  const approvals: unknown[] = [];
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({ json: { access, node_id: "aidash://test" } });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    if (path === "/api/tenants/alpha/approval-decider")
      return route.fulfill({ json: builtInApprovalDecider });
    if (path === "/api/tenants/alpha/execution-settings")
      return route.fulfill({ json: defaultExecutionSettings });
    if (path === "/api/tenants/alpha/administration")
      return route.fulfill({
        json: {
          tenant: "alpha",
          actions: ["registration.read", "registration.approve"],
          assignable_groups: ["members"],
          policy_revision: 3,
        },
      });
    // The Invitation proposed `reviewers`, which is no longer assignable.
    if (path === "/api/tenants/alpha/registrations")
      return route.fulfill({
        json: [
          {
            id: "request-dave",
            identity: {
              id: "identity-dave",
              verified_email: "dave@example.test",
              display_name: "dave",
            },
            expires_at: "2026-10-20T00:00:00Z",
            proposed_groups: ["members", "reviewers"],
          },
        ],
      });
    if (path === "/api/tenants/alpha/registrations/request-dave/approve") {
      approvals.push(request.postDataJSON());
      return route.fulfill({ json: {} });
    }
    if (path === "/api/tenants/alpha/org-chart")
      return route.fulfill({ json: emptyOrgChart });
    return route.fulfill({ json: [] });
  });
  await page.goto("/trust?view=authorization");
  await expect(page.getByRole("checkbox", { name: "members" })).toBeChecked();
  await expect(page.getByRole("checkbox", { name: "reviewers" })).toHaveCount(
    0,
  );
  await page.getByLabel("New user subject").fill("dave");
  await page.getByRole("button", { name: "Approve", exact: true }).click();
  await expect
    .poll(() => approvals)
    .toEqual([{ subject: "dave", groups: ["members"] }]);
});

test("a Deployment Administrator invites a Tenant's first administrator and approves what each Invitation proposed", async ({
  page,
}) => {
  await installBearerDashboard(page, "fixture");
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  // This Deployment issues Invitations.
  await page.route("**/auth/session", (route) =>
    route.fulfill({
      json: {
        id: "fixture-browser-session",
        deployment_administrator: true,
        mappings: [],
        invitations: true,
      },
    }),
  );
  const administrator = { kind: "deployment_administrator" };
  const request = (id: string, invitation: string, groups: string[]) => ({
    id,
    identity_id: `identity-${id}`,
    status: "pending",
    created_at: "2026-10-17T00:00:00Z",
    expires_at: "2026-10-24T00:00:00Z",
    decided_at: null,
    tenant: "beta",
    invitation_id: invitation,
    proposed_groups: groups,
  });
  const issued: unknown[] = [];
  const approvals: unknown[] = [];
  await page.route("**/api/**", async (route) => {
    const call = route.request();
    const path = new URL(call.url()).pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({
        json: { access: administrator, node_id: "aidash://test" },
      });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access: administrator,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    // A Tenant created by a Deployment Administrator: nobody is in it yet.
    if (path === "/api/authorization/beta")
      return route.fulfill({
        json: {
          revision: 1,
          bundle: {
            tenant: "beta",
            groups: {
              administrators: { roles: ["administrator"], assignable: true },
              members: { roles: ["member"], assignable: true },
              auditors: { roles: ["auditor"] },
            },
            roles: {},
            subjects: {},
            policies: [],
          },
        },
      });
    if (path === "/api/tenants/beta/invitations" && call.method() === "POST") {
      issued.push(call.postDataJSON());
      return route.fulfill({
        status: 201,
        json: {
          id: "invitation-erin",
          tenant: "beta",
          link: "http://127.0.0.1/invitations/beta#erin-secret",
          secret: "erin-secret",
          groups: ["administrators"],
          expires_at: "2026-10-24T00:00:00Z",
        },
      });
    }
    if (path === "/api/dashboard/registrations")
      return route.fulfill({
        json: [
          request("erin", "invitation-erin", ["administrators"]),
          request("frank", "invitation-frank", ["members"]),
          // A request without an Invitation proposes nothing.
          { ...request("grace", "", []), invitation_id: null },
        ],
      });
    if (path === "/api/dashboard/registrations/frank/approve") {
      approvals.push(call.postDataJSON());
      return route.fulfill({ json: {} });
    }
    return route.fulfill({ json: [] });
  });
  await page.goto("/trust?view=authorization");

  // The queue starts each approval from what its Invitation proposed.
  const queued = (id: string) =>
    page.locator("li").filter({ hasText: `identity-${id}` });
  const groups = "Groups, if the subject is new (comma-separated)";
  await expect(queued("erin").getByLabel(groups)).toHaveValue("administrators");
  await expect(queued("frank").getByLabel(groups)).toHaveValue("members");
  await expect(queued("grace").getByLabel(groups)).toHaveValue("");
  await queued("frank").getByLabel("User subject").fill("frank");
  await queued("frank")
    .getByRole("button", { name: "Approve mapping", exact: true })
    .click();
  await expect
    .poll(() => approvals)
    .toEqual([{ tenant: "beta", subject: "frank", groups: ["members"] }]);

  // The Tenant's view issues Invitations into its Assignable Groups only.
  const open = page
    .locator("form")
    .filter({ has: page.locator('input[name="tenant"]') });
  await open.locator('input[name="tenant"]').fill("beta");
  await open.getByRole("button", { name: "Open", exact: true }).click();
  await expect(page.getByRole("checkbox", { name: "members" })).toBeChecked();
  await expect(
    page.getByRole("checkbox", { name: "Join directly" }),
  ).toBeChecked();
  await expect(page.getByRole("checkbox", { name: "auditors" })).toHaveCount(0);
  await page.getByRole("checkbox", { name: "administrators" }).check();
  await page.getByRole("checkbox", { name: "members" }).uncheck();
  await page
    .getByRole("button", { name: "Create invitation link", exact: true })
    .click();
  await expect(
    page.getByText("http://127.0.0.1/invitations/beta#erin-secret"),
  ).toBeVisible();
  expect(issued).toEqual([
    {
      groups: ["administrators"],
      expires_in_seconds: 604_800,
      join_directly: true,
    },
  ]);
});

test("deleting the Tenant needs its name typed, and leaving asks to confirm", async ({
  page,
}) => {
  await installBearerDashboard(page, "fixture", {
    tenant: "alpha",
    name: "alice",
  });
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  const deletions: unknown[] = [];
  const leaves: string[] = [];
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({ json: { access, node_id: "aidash://test" } });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    if (path === "/api/tenants/alpha/approval-decider")
      return route.fulfill({ json: builtInApprovalDecider });
    if (path === "/api/tenants/alpha/execution-settings")
      return route.fulfill({ json: defaultExecutionSettings });
    if (path === "/api/tenants/alpha/administration")
      return route.fulfill({
        json: {
          tenant: "alpha",
          actions: ["mapping.read", "tenant.delete"],
          assignable_groups: ["members"],
          policy_revision: 3,
        },
      });
    if (path === "/api/tenants/alpha/deletion") {
      deletions.push(request.postDataJSON());
      return route.fulfill({
        json: {
          tenant: "alpha",
          deleted_at: "2026-10-17T00:00:00Z",
          deleted_by_kind: "tenant_administrator",
          purge_after: "2026-11-16T00:00:00Z",
          purged_at: null,
        },
      });
    }
    if (path === "/api/tenants/alpha/leave") {
      leaves.push(request.method());
      return route.fulfill({
        status: 409,
        json: {
          error:
            "appoint another Tenant Administrator or delete the Tenant before leaving",
        },
      });
    }
    if (path === "/api/tenants/alpha/org-chart")
      return route.fulfill({ json: emptyOrgChart });
    return route.fulfill({ json: [] });
  });
  await page.goto("/trust?view=authorization");

  const remove = page.getByRole("button", { name: "Delete Tenant" });
  await expect(remove).toBeDisabled();
  await page.getByLabel("Type the Tenant name alpha to confirm").fill("Alpha");
  await expect(remove).toBeDisabled();
  await page.getByLabel("Type the Tenant name alpha to confirm").fill("alpha");
  await remove.click();
  await expect.poll(() => deletions).toEqual([{ confirmation: "alpha" }]);

  await page.getByRole("button", { name: "Leave Tenant" }).click();
  expect(leaves).toEqual([]);
  await page.getByRole("button", { name: "Leave now" }).click();
  await expect(
    page.getByText("You are the last Tenant Administrator."),
  ).toBeVisible();
  expect(leaves).toEqual(["POST"]);
});

test("a Deployment Administrator restores what the server marks restorable and leaves a Tenant it deleted", async ({
  page,
}) => {
  await installBearerDashboard(page, "fixture");
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  await page.route("**/auth/session", (route) =>
    route.fulfill({
      json: {
        id: "fixture-browser-session",
        deployment_administrator: true,
        mappings: [],
        invitations: false,
      },
    }),
  );
  const administrator = { kind: "deployment_administrator" };
  const deletion = (tenant: string) => ({
    tenant,
    deleted_at: "2026-10-17T00:00:00Z",
    deleted_by_kind: "deployment_administrator",
    purge_after: "2026-11-16T00:00:00Z",
    purged_at: null,
  });
  const record = (name: string, restorable: boolean) => ({
    name,
    label: null,
    personal: false,
    created_at: "2026-10-01T00:00:00Z",
    created_by_kind: "deployment_administrator",
    deletion: deletion(name),
    restorable,
  });
  let policyReads = 0;
  await page.route("**/api/**", async (route) => {
    const call = route.request();
    const path = new URL(call.url()).pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({
        json: { access: administrator, node_id: "aidash://test" },
      });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access: administrator,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    if (path === "/api/tenants")
      // The server's clock decides; whatever this device's clock says.
      return route.fulfill({
        json: [record("open-otter", true), record("late-lark", false)],
      });
    if (path === "/api/authorization/beta") {
      policyReads += 1;
      return route.fulfill({
        json: {
          revision: 1,
          bundle: {
            tenant: "beta",
            groups: {},
            roles: {},
            subjects: {},
            policies: [],
          },
        },
      });
    }
    if (path === "/api/tenants/beta/deletion")
      return route.fulfill({ json: deletion("beta") });
    return route.fulfill({ json: [] });
  });
  await page.goto("/trust?view=authorization");

  const listed = (name: string) => page.locator("li").filter({ hasText: name });
  await expect(listed("open-otter")).toContainText("Deleted; restorable until");
  await expect(
    listed("open-otter").getByRole("button", { name: "Restore" }),
  ).toHaveCount(1);
  await expect(listed("late-lark")).toContainText("the restore deadline");
  await expect(
    listed("late-lark").getByRole("button", { name: "Restore" }),
  ).toHaveCount(0);

  // Deleting the open Tenant closes its view, so its policy is not polled.
  const open = page
    .locator("form")
    .filter({ has: page.locator('input[name="tenant"]') });
  await open.locator('input[name="tenant"]').fill("beta");
  await open.getByRole("button", { name: "Open", exact: true }).click();
  await page.getByLabel("Type the Tenant name beta to confirm").fill("beta");
  await page.getByRole("button", { name: "Delete Tenant" }).click();
  await expect(page.getByRole("button", { name: "Delete Tenant" })).toHaveCount(
    0,
  );
  const reads = policyReads;
  await page.waitForTimeout(6_000);
  expect(policyReads).toBe(reads);
});

test("a member issues its own API token, and a policy reader simulates without recording (#363)", async ({
  page,
}) => {
  await installBearerDashboard(page, "fixture", {
    tenant: "alpha",
    name: "alice",
  });
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  const issued: unknown[] = [];
  await page.route("**/api/**", async (route) => {
    const url = new URL(route.request().url());
    const path = url.pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({ json: { access, node_id: "aidash://test" } });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    if (path === "/api/tenants/alpha/approval-decider")
      return route.fulfill({ json: builtInApprovalDecider });
    if (path === "/api/tenants/alpha/data-protection")
      return route.fulfill({ json: dataProtection });
    if (path === "/api/tenants/alpha/data-protection/impact")
      return route.fulfill({ json: dataProtectionImpact });
    if (path === "/api/tenants/alpha/execution-settings")
      return route.fulfill({ json: defaultExecutionSettings });
    if (path === "/api/tenants/alpha/administration")
      return route.fulfill({
        json: {
          tenant: "alpha",
          actions: ["policy.read", "credential.create"],
          assignable_groups: ["members"],
          policy_revision: 3,
        },
      });
    if (path === "/api/authorization/alpha")
      return route.fulfill({
        json: {
          revision: 3,
          bundle: {
            tenant: "alpha",
            subjects: { alice: { kind: "user", groups: ["members"] } },
            groups: { members: { roles: [], assignable: true } },
            roles: {},
            policies: [],
          },
        },
      });
    if (path === "/api/authorization/alpha/credentials") {
      if (route.request().method() === "POST") {
        issued.push(route.request().postDataJSON());
        return route.fulfill({
          json: {
            credential: {
              id: "00000000-0000-0000-0000-000000000009",
              tenant: "alpha",
              subject: "alice",
              created_at: "2026-10-18T00:00:00Z",
              expires_at: "2026-10-18T01:00:00Z",
              revoked_at: null,
              issued_by: "oidc:identity-alice",
              mapping_id: "fixture-mapping",
            },
            token: "aidash_subject_alpha_fixture",
          },
        });
      }
      // Without `credential.read`, a member lists only its own tokens.
      expect(url.searchParams.get("mine")).toBe("true");
      return route.fulfill({ json: [] });
    }
    if (path === "/api/tenants/alpha/org-chart")
      return route.fulfill({ json: emptyOrgChart });
    return route.fulfill({ json: [] });
  });
  await page.goto("/trust?view=authorization");
  await expect(page.getByText("Your API tokens")).toBeVisible();
  await page
    .getByRole("button", { name: "Issue credential", exact: true })
    .first()
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByRole("button", { name: "Issue credential" }).click();
  await expect(page.getByRole("dialog").getByRole("textbox")).toHaveValue(
    "aidash_subject_alpha_fixture",
  );
  expect(issued).toEqual([{ subject: "alice", expires_in_seconds: 3600 }]);
  await page.getByRole("button", { name: "I have saved the token" }).click();
  // The policy is readable, but neither editable nor recordable here.
  await expect(page.getByText("Policy bundle")).toBeVisible();
  await expect(
    page.getByRole("button", { name: "Edit access policy" }),
  ).toHaveCount(0);
  await expect(
    page.getByText("Save this decision to the audit history"),
  ).toHaveCount(0);
});

test("a policy reader allowed to issue credentials but not to list them can still issue one (#363)", async ({
  page,
}) => {
  await installBearerDashboard(page, "fixture", {
    tenant: "alpha",
    name: "alice",
  });
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  const listed: string[] = [];
  await page.route("**/api/**", async (route) => {
    const url = new URL(route.request().url());
    const path = url.pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({ json: { access, node_id: "aidash://test" } });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    if (path === "/api/tenants/alpha/approval-decider")
      return route.fulfill({ json: builtInApprovalDecider });
    if (path === "/api/tenants/alpha/data-protection")
      return route.fulfill({ json: dataProtection });
    if (path === "/api/tenants/alpha/data-protection/impact")
      return route.fulfill({ json: dataProtectionImpact });
    if (path === "/api/tenants/alpha/execution-settings")
      return route.fulfill({ json: defaultExecutionSettings });
    if (path === "/api/tenants/alpha/administration")
      return route.fulfill({
        json: {
          tenant: "alpha",
          actions: ["policy.read", "credential.issue"],
          issuable_subjects: ["ci"],
          assignable_groups: [],
          policy_revision: 3,
        },
      });
    if (path === "/api/authorization/alpha")
      return route.fulfill({
        json: {
          revision: 3,
          bundle: {
            tenant: "alpha",
            subjects: {
              alice: { kind: "user", groups: [] },
              ci: { kind: "service", groups: [] },
            },
            groups: {},
            roles: {},
            policies: [],
          },
        },
      });
    if (path === "/api/authorization/alpha/credentials") {
      if (url.searchParams.get("mine") !== "true") listed.push(url.search);
      return route.fulfill({ json: [] });
    }
    if (path === "/api/tenants/alpha/org-chart")
      return route.fulfill({ json: emptyOrgChart });
    return route.fulfill({ json: [] });
  });
  await page.goto("/trust?view=authorization");
  await expect(
    page.getByRole("button", { name: "Issue credential", exact: true }),
  ).toHaveCount(1);
  await expect(page.getByText("Subject credentials")).toBeVisible();
  // The Tenant's credential list stays unread without `credential.read`.
  await page.waitForTimeout(1_000);
  expect(listed).toEqual([]);
});

test("Tenant Secrets clear values after writing and edit hosts without returning the value", async ({
  page,
}) => {
  await installBearerDashboard(page, "fixture", {
    tenant: "alpha",
    name: "alice",
  });
  await page.addInitScript(() =>
    localStorage.setItem("aidash-locale", "en-US"),
  );
  const writes: { method: string; body: Record<string, unknown> }[] = [];
  let items: Record<string, unknown>[] = [];
  await page.route("**/api/**", async (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    if (path === "/api/events/stream") return route.abort();
    if (path === "/api/session")
      return route.fulfill({ json: { access, node_id: "aidash://test" } });
    if (path === "/api/state")
      return route.fulfill({
        json: {
          access,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.4",
            key: null,
          },
          registry: [],
          threads: [],
          tasks: [],
          artifacts: [],
          events: [],
          runs: [],
          conversations: [],
          next_cursors: {
            threads: null,
            tasks: null,
            runs: null,
            artifacts: null,
            human_requests: null,
            conversations: null,
          },
          human_requests: [],
          installations: [],
        },
      });
    if (path === "/api/mesh")
      return route.fulfill({ json: { nodes: [], errors: [] } });
    if (path === "/api/tenants/alpha/execution-settings")
      return route.fulfill({ json: defaultExecutionSettings });
    if (path === "/api/tenants/alpha/administration")
      return route.fulfill({
        json: {
          tenant: "alpha",
          actions: ["secret.manage", "secret.use"],
          assignable_groups: [],
          policy_revision: 1,
        },
      });
    if (path === "/api/tenants/alpha/approval-decider")
      return route.fulfill({ json: builtInApprovalDecider });
    if (path === "/api/tenants/alpha/secrets")
      return route.fulfill({ json: items });
    if (path === "/api/tenants/alpha/secrets/image-key") {
      const body = request.postDataJSON();
      writes.push({ method: request.method(), body });
      items =
        request.method() === "DELETE"
          ? []
          : [
              {
                name: "image-key",
                owner: body.owner,
                hosts: body.hosts,
                revision: Number(body.expected_revision) + 1,
                fingerprint: "fingerprint-296",
                last4: "-296",
              },
            ];
      return route.fulfill({ json: items[0] ?? {} });
    }
    if (path === "/api/tenants/alpha/org-chart")
      return route.fulfill({ json: emptyOrgChart });
    return route.fulfill({ json: [] });
  });
  await page.goto("/trust?view=authorization");
  const panel = page.locator("section.panel").filter({
    has: page.getByRole("heading", { name: "Tenant Secrets", exact: true }),
  });
  await panel.getByLabel("Name", { exact: true }).fill("image-key");
  await panel.getByLabel("Allowed hosts").fill("api.example.test");
  await panel
    .getByLabel("Value (leave empty to keep the current value)")
    .fill("browser-canary-never-persist-296");
  await panel.getByRole("button", { name: "Save", exact: true }).click();
  await expect(
    panel.getByText("fingerprint-296", { exact: false }),
  ).toBeVisible();
  await expect(panel.locator('input[type="password"]')).toHaveValue("");
  expect(writes[0]).toEqual({
    method: "PUT",
    body: {
      owner: "me",
      expected_revision: 0,
      hosts: ["api.example.test"],
      value: "browser-canary-never-persist-296",
    },
  });
  const persisted = await page.evaluate(() =>
    JSON.stringify([
      Object.entries(localStorage),
      Object.entries(sessionStorage),
    ]),
  );
  expect(persisted).not.toContain("browser-canary-never-persist-296");
  await panel.getByRole("button", { name: "Edit", exact: true }).click();
  await panel.getByLabel("Allowed hosts").fill("other.example.test");
  await panel.getByRole("button", { name: "Save", exact: true }).click();
  await expect.poll(() => writes.length).toBe(2);
  expect(writes[1].body).toEqual({
    owner: "me",
    expected_revision: 1,
    hosts: ["other.example.test"],
  });
  await panel.getByRole("button", { name: "Delete", exact: true }).click();
  await expect.poll(() => writes.length).toBe(3);
  expect(writes[2]).toEqual({
    method: "DELETE",
    body: { owner: "me", expected_revision: 2 },
  });
  await expect(
    panel.getByText("fingerprint-296", { exact: false }),
  ).toHaveCount(0);
});

test("readable mappings and item-scoped issuance support peer writes without credential reads", async ({
  page,
}) => {
  await setup(page, {
    locale: "en-US",
    subject: true,
    tenantActions: ["peer_mapping.read", "peer_mapping.update"],
  });
  let policyReads = 0;
  let credentialReads = 0;
  const mappedCredential = "00000000-0000-4000-8000-000000000002";
  const writes: unknown[] = [];
  const existing = {
    tenant: "acme",
    node: defaultNode.name,
    source_node: "aidash://home/remote-node",
    source_subject: "ci",
    credential_id: mappedCredential,
    enabled: true,
    revision: 7,
    actor: "alice",
    updated_at: "2026-10-23T00:00:00Z",
  };
  const issued = {
    id: "00000000-0000-4000-8000-000000000001",
    tenant: "acme",
    subject: "ci",
    created_at: "2026-10-23T00:00:00Z",
    expires_at: "2099-10-23T00:00:00Z",
    revoked_at: null,
    issued_by: "alice",
    mapping_id: null,
  };
  await page.route("**/api/tenants/acme/administration", (route) =>
    route.fulfill({
      json: {
        tenant: "acme",
        actions: ["peer_mapping.read", "peer_mapping.update"],
        issuable_subjects: ["ci"],
        assignable_groups: [],
        policy_revision: 1,
      },
    }),
  );
  await page.route("**/api/authorization/acme", (route) => {
    policyReads++;
    return route.fulfill({
      status: 403,
      json: { error: "policy read denied" },
    });
  });
  await page.route("**/api/authorization/acme/credentials**", (route) => {
    const request = route.request();
    if (request.method() === "POST") {
      expect(request.postDataJSON().subject).toBe("ci");
      return route.fulfill({
        json: { credential: issued, token: "fixture-issued-once" },
      });
    }
    if (!new URL(request.url()).searchParams.has("mine")) credentialReads++;
    return route.fulfill({ json: [] });
  });
  await page.route("**/api/authorization/acme/peer-mappings**", (route) => {
    if (route.request().method() === "GET")
      return route.fulfill({ json: [existing] });
    writes.push(route.request().postDataJSON());
    return route.fulfill({ json: { ...existing, revision: 8 } });
  });
  await page.goto("/trust?view=authorization");
  await page
    .getByRole("button", { name: "Edit peer mapping", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await expect(
    dialog.getByLabel("Local credential", { exact: true }),
  ).toHaveValue(mappedCredential);
  await expect(
    dialog.locator(`option[value="${mappedCredential}"]`),
  ).toHaveText(mappedCredential);
  await dialog
    .getByRole("button", { name: "Save and enable mapping", exact: true })
    .click();
  await expect.poll(() => writes.length).toBe(1);
  expect(writes[0]).toEqual({
    node: existing.node,
    source_node: existing.source_node,
    source_subject: existing.source_subject,
    credential_id: mappedCredential,
    enabled: true,
    expected_revision: 7,
  });
  await page
    .getByRole("button", { name: "Issue credential", exact: true })
    .click();
  await expect(dialog.getByLabel("Subject", { exact: true })).toHaveValue("ci");
  await dialog
    .getByRole("button", { name: "Issue credential", exact: true })
    .click();
  await expect(dialog.getByRole("textbox")).toHaveValue("fixture-issued-once");
  await dialog
    .getByRole("button", { name: "I have saved the token", exact: true })
    .click();
  await page
    .getByRole("button", { name: "Add peer mapping", exact: true })
    .click();
  await dialog
    .getByLabel("Local credential", { exact: true })
    .selectOption(mappedCredential);
  await expect(
    dialog.getByLabel("Local credential", { exact: true }),
  ).toHaveValue(mappedCredential);
  await expect(
    dialog
      .getByLabel("Local credential", { exact: true })
      .locator(`option[value="${issued.id}"]`),
  ).toBeEnabled();
  await dialog
    .getByLabel("Local credential", { exact: true })
    .selectOption(issued.id);
  await expect(
    dialog.getByLabel("Local credential", { exact: true }),
  ).toHaveValue(issued.id);
  expect(policyReads).toBe(0);
  expect(credentialReads).toBe(0);
});

test("self-issued credentials poll bounded pages and keep older active credentials revocable", async ({
  page,
}) => {
  await setup(page, { locale: "en-US", subject: true, tenantActions: [] });
  const offsets: number[] = [];
  const revoked: string[] = [];
  const row = (id: string, ended = true) => ({
    id,
    tenant: "acme",
    subject: "alice",
    created_at: "2026-10-23T00:00:00Z",
    expires_at: "2099-10-23T00:00:00Z",
    revoked_at: ended ? "2026-10-23T01:00:00Z" : null,
    issued_by: "alice",
    mapping_id: "mapping",
  });
  await page.route("**/api/authorization/acme/credentials**", (route) => {
    const request = route.request();
    if (request.method() === "POST") {
      revoked.push(new URL(request.url()).pathname);
      return route.fulfill({ json: row("older-active") });
    }
    const offset = Number(
      new URL(request.url()).searchParams.get("offset") ?? 0,
    );
    if (new URL(request.url()).searchParams.get("active") === "true")
      return route.fulfill({
        json: revoked.length ? [] : [row("older-active", false)],
      });
    offsets.push(offset);
    return route.fulfill({
      json:
        offset === 0
          ? Array.from({ length: 200 }, (_, n) => row(`history-${n}`))
          : [row("older-active", revoked.length > 0)],
    });
  });
  await page.goto("/trust?view=authorization");
  await expect(
    page.getByRole("button", { name: "Revoke", exact: true }),
  ).toBeVisible();
  expect(offsets).not.toContain(200);
  await page.getByRole("button", { name: "Revoke", exact: true }).click();
  await page
    .getByRole("dialog")
    .getByRole("button", { name: "Confirm revocation", exact: true })
    .click();
  await expect
    .poll(() => revoked)
    .toContain("/api/authorization/acme/credentials/older-active/revoke");
  // Revoking invalidates both credential reads, so the merged list loses its
  // only revocable row and the panel re-lays out. Wait for that refresh to
  // land; clicking Next mid-refresh lets the moving button swallow the click.
  await expect(
    page.getByRole("button", { name: "Revoke", exact: true }),
  ).toHaveCount(0);
  const next = page.getByRole("button", { name: "Next", exact: true });
  await expect(next).toBeEnabled();
  await next.press("Enter");
  await expect.poll(() => offsets).toContain(200);
});

test("cached policy details disappear when policy.read is removed", async ({
  page,
}) => {
  await page.clock.install();
  await setup(page, { locale: "en-US", subject: true });
  let readable = true;
  await page.route("**/api/tenants/acme/administration", (route) =>
    route.fulfill({
      json: {
        tenant: "acme",
        actions: readable
          ? ["policy.read", "policy.update", "credential.read"]
          : ["credential.read"],
        issuable_subjects: [],
        assignable_groups: [],
        policy_revision: 1,
      },
    }),
  );
  await page.route("**/api/authorization/acme", (route) =>
    route.fulfill({
      json: {
        revision: 1,
        bundle: {
          tenant: "acme",
          subjects: { alice: { kind: "user" } },
          policies: [],
        },
      },
    }),
  );
  await page.goto("/trust?view=authorization");
  await expect(page.getByText("Policy bundle", { exact: true })).toBeVisible();
  await page
    .getByRole("navigation", { name: "Main navigation" })
    .getByRole("button", { name: "Creator", exact: true })
    .click();
  readable = false;
  await page.clock.fastForward(2000);
  await page
    .getByRole("navigation", { name: "Main navigation" })
    .getByRole("button", { name: "Trust", exact: true })
    .click();
  await page
    .getByRole("button", { name: "Access and accounts", exact: true })
    .click();
  await expect(
    page.getByText("Subject credentials", { exact: true }),
  ).toBeVisible();
  await expect(page.getByText("Policy bundle", { exact: true })).toHaveCount(0);
  await expect(
    page.getByRole("button", { name: "Edit policy", exact: true }),
  ).toHaveCount(0);
});

for (const peerEdit of [true, false]) {
  test(`an open ${peerEdit ? "peer edit" : "credential revoke"} dialog hides cached details after permission loss`, async ({
    page,
  }) => {
    await page.clock.install();
    await setup(page, { locale: "en-US", subject: true });
    let readable = true;
    let authorityReads = 0;
    await page.route("**/api/tenants/acme/administration", (route) => {
      authorityReads++;
      return route.fulfill({
        json: {
          tenant: "acme",
          actions: peerEdit
            ? readable
              ? ["peer_mapping.read", "peer_mapping.update"]
              : ["peer_mapping.update"]
            : readable
              ? ["credential.read", "credential.revoke", "credential.issue"]
              : ["credential.issue"],
          issuable_subjects: peerEdit ? [] : ["ci"],
          assignable_groups: [],
          policy_revision: 1,
        },
      });
    });
    await page.route("**/api/authorization/acme/credentials**", (route) =>
      route.fulfill({
        json:
          peerEdit || new URL(route.request().url()).searchParams.has("mine")
            ? []
            : [
                {
                  id: "00000000-0000-4000-8000-000000000777",
                  tenant: "acme",
                  subject: "private-service",
                  created_at: "2026-10-23T00:00:00Z",
                  expires_at: "2099-10-23T00:00:00Z",
                  revoked_at: null,
                  issued_by: "alice",
                  mapping_id: null,
                },
              ],
      }),
    );
    await page.route("**/api/authorization/acme/peer-mappings**", (route) =>
      route.fulfill({
        json: [
          {
            tenant: "acme",
            node: defaultNode.name,
            source_node: "aidash://remote/private-source",
            source_subject: "private-subject",
            credential_id: "private-credential",
            enabled: true,
            revision: 1,
            actor: "alice",
            updated_at: "2026-10-23T00:00:00Z",
          },
        ],
      }),
    );
    await page.goto("/trust?view=authorization");
    await page
      .getByRole("button", {
        name: peerEdit ? "Edit peer mapping" : "Revoke",
        exact: true,
      })
      .click();
    const dialog = page.getByRole("dialog");
    if (peerEdit) {
      await expect(
        dialog.getByLabel("Source node", { exact: true }),
      ).toHaveValue("aidash://remote/private-source");
      await expect(
        page.getByText("aidash://remote/private-source", { exact: true }),
      ).toBeVisible();
    } else {
      await expect(
        dialog.getByText("private-service", { exact: true }),
      ).toBeVisible();
    }
    readable = false;
    await page.clock.fastForward(2000);
    // Refresh authority while the edit remains mounted, as on returning to the tab.
    await page.evaluate(() =>
      window.dispatchEvent(new Event("visibilitychange")),
    );
    await expect.poll(() => authorityReads).toBeGreaterThan(1);
    await expect(dialog).toHaveCount(0);
    await expect(
      page.getByText(
        peerEdit ? "aidash://remote/private-source" : "private-service",
        { exact: true },
      ),
    ).toHaveCount(0);
    // Remaining write authority permits new work without revealing cached records.
    await page
      .getByRole("button", {
        name: peerEdit ? "Add peer mapping" : "Issue credential",
        exact: true,
      })
      .click();
    await expect(
      dialog.getByLabel(peerEdit ? "Source node" : "Subject", {
        exact: true,
      }),
    ).toHaveValue(peerEdit ? "" : "ci");
  });
}

for (const role of ["administrator", "member", "node administrator"] as const) {
  test(`Tenant Configurator entry points for ${role}`, async ({ page }) => {
    await setup(page, { configuratorRole: role, locale: "en-US" });
    await page.goto("/settings?view=node");
    const configure = page.getByRole("button", {
      name: "Ask an agent to configure this Tenant",
    });
    if (role === "administrator") {
      let payload: unknown;
      await page.route("**/api/tenants/*/configurator/threads", (r) => {
        payload = r.request().postDataJSON();
        return r.fulfill({ json: { id: "thread-one" } });
      });
      await configure.click();
      const dialog = page.getByRole("dialog");
      await dialog
        .getByRole("textbox", { name: "Request", exact: true })
        .fill("Set the retention policy");
      await dialog.getByRole("button", { name: "Send request" }).click();
      await expect
        .poll(() => payload)
        .toMatchObject({ request: "Set the retention policy" });
    } else {
      await expect(
        page.getByRole("button", { name: "New request", exact: true }),
      ).toBeVisible();
      await expect(configure).toHaveCount(0);
      await page
        .getByRole("button", { name: "New request", exact: true })
        .click();
      await expect(
        page.getByRole("dialog").locator('option[value="researcher@1.0.0"]'),
      ).toHaveCount(0);
      await expect(
        page
          .getByRole("dialog")
          .locator('option[value="aidash.tenant-configurator@0.1.0"]'),
      ).toHaveCount(0);
    }
  });
}

test("the Deployment locks plan usage while the Tenant can edit its other settings", async ({
  page,
}) => {
  await setup(page, {
    locale: "en-US",
    subject: true,
    tenantActions: ["policy.read", "policy.update"],
  });
  const settings = {
    ...dataProtection,
    effective: { ...dataProtectionPolicy, forbid_plan_connections: true },
    deployment_forbids_plan_connections: true,
  };
  await page.route("**/api/tenants/acme/data-protection", (route) =>
    route.fulfill({ json: settings }),
  );
  await page.route("**/api/tenants/acme/data-protection/impact", (route) =>
    route.fulfill({ json: dataProtectionImpact }),
  );
  await page.goto("/trust?view=authorization");
  const plans = page.getByRole("checkbox", {
    name: "Forbid ChatGPT subscriptions (Plan Connections)",
  });
  await expect(plans).toBeChecked();
  await expect(plans).toBeDisabled();
  await expect(
    page.getByText("This Deployment forbids Plan Connections"),
  ).toBeVisible();
  const keyless = page.getByRole("checkbox", { name: /Forbid.*Keyless/i });
  await keyless.check();
  const form = keyless.locator("xpath=ancestor::fieldset/parent::*");
  const saving = page.waitForRequest(
    (req) => req.method() === "PUT" && req.url().endsWith("/data-protection"),
  );
  await form.getByRole("button", { name: "Save", exact: true }).click();
  expect((await saving).postDataJSON()).toMatchObject({
    forbid_keyless_endpoints: true,
    forbid_plan_connections: false,
  });
});

test.describe("Tenant decision history", () => {
  const acme = { id: "fixture-mapping", tenant: "acme", subject: "alice" };
  const reader = {
    tenant: "acme",
    revision: 3,
    subject: "acme-drive-reader",
    action: "node.administer",
    resource_kind: "node",
    resource_id: defaultNode.name,
    run: "c7000000-0000-4000-8000-000000000001",
    remote_grant: null,
    created_at: "2026-12-16T10:00:00Z",
  };
  const denial = {
    ...reader,
    sequence: 31,
    decision: {
      allowed: false,
      reason: "explicit_deny",
      matched_policies: ["deny-administration"],
      effective_roles: [],
      revision: 3,
    },
  };
  const first = {
    ...denial,
    kind: "auxiliary_denial",
    counts: {
      tenant: "acme",
      sequence: 31,
      decision_sequence: 31,
      step_id: "c7000000-0000-4000-8000-000000000002",
      group_id: "c7000000-0000-4000-8000-000000000003",
      increment: 0,
      evaluations: 1,
      reuses: 0,
      total_evaluations: 1,
      total_reuses: 0,
      complete: false,
      created_at: reader.created_at,
    },
  };
  const update = {
    ...reader,
    sequence: 34,
    created_at: "2026-12-16T10:00:01Z",
    kind: "auxiliary_increment",
    reason: "explicit_deny",
    counts: {
      ...first.counts,
      sequence: 34,
      increment: 1,
      evaluations: 0,
      reuses: 359,
      total_reuses: 359,
      created_at: "2026-12-16T10:00:01Z",
    },
  };
  // The final marker contributes no new checks. It carries the saved totals.
  const final = {
    ...update,
    sequence: 38,
    created_at: "2026-12-16T10:00:02Z",
    counts: {
      ...update.counts,
      sequence: 38,
      increment: 2,
      reuses: 0,
      complete: true,
      created_at: "2026-12-16T10:00:02Z",
    },
  };
  const allowed = {
    ...reader,
    sequence: 1,
    run: null,
    subject: "alice",
    action: "node.use",
    created_at: "2026-12-16T09:59:00Z",
    decision: {
      allowed: true,
      reason: "allowed",
      matched_policies: ["use-node"],
      effective_roles: [],
      revision: 3,
    },
  };

  function history(page: Page) {
    return page.locator("section.panel").filter({
      has: page.getByRole("heading", {
        name: "Decision audit history",
        exact: true,
      }),
    });
  }

  type HistoryRows = readonly { tenant: string; sequence: number }[];
  async function serveHistory(
    page: Page,
    mapping: typeof acme,
    records: () => HistoryRows | Promise<HistoryRows>,
  ) {
    const base = `/api/authorization/${mapping.tenant}`;
    await page.route(
      (url) =>
        url.pathname === base + "/decisions" ||
        url.pathname === base + "/safety-stops",
      async (route) => {
        const request = route.request();
        const context = request.headers()["x-aidash-context"];
        if (context !== `mapping:${mapping.tenant}:${mapping.id}`)
          return route.fulfill({ status: 403, json: { error: "Forbidden" } });
        expect(request.method()).toBe("GET");
        const url = new URL(request.url());
        if (url.pathname.endsWith("/safety-stops"))
          return route.fulfill({ json: [] });
        const query = url.searchParams;
        expect(query.get("include_counts")).toBe("true");
        expect(query.get("after")).toMatch(/^\d+$/);
        const after = Number(query.get("after"));
        const limit = Number(query.get("limit"));
        expect(limit).toBe(25);
        const events = await records();
        expect(events.every((row) => row.tenant === mapping.tenant)).toBe(true);
        return route.fulfill({
          json: events.filter((row) => row.sequence > after).slice(0, limit),
        });
      },
    );
  }

  async function member(
    page: Page,
    action: "credential.read" | "decision.read" = "decision.read",
  ) {
    await setup(page, {
      locale: "en-US",
      subject: true,
      tenantActions: [action],
      withoutWork: true,
    });
  }

  test("a Tenant member with only credential.read cannot open decision history", async ({
    page,
  }) => {
    await member(page, "credential.read");
    await page.route("**/api/authorization/acme/credentials**", (route) =>
      route.fulfill({ json: [] }),
    );
    let reads = 0;
    await page.route("**/api/authorization/acme/decisions**", (route) => {
      reads++;
      return route.fulfill({ status: 403, json: { error: "Forbidden" } });
    });
    await page.goto("/trust?view=authorization");
    await expect(
      page.getByRole("heading", { name: "Subject credentials", exact: true }),
    ).toBeVisible();
    await expect(history(page)).toHaveCount(0);
    expect(reads).toBe(0);
  });

  test("shows the saved lower bound and final totals when a page starts with a count update", async ({
    page,
  }) => {
    await member(page);
    // Fill the first page with ordinary decisions and the first denial.
    // Other Tenants can consume sequence numbers between these events.
    const reads = Array.from({ length: 24 }, (_, i) => ({
      ...allowed,
      sequence: i + 1,
    }));
    await serveHistory(page, acme, () => [...reads, first, update, final]);
    await page.goto("/creator");
    await page
      .getByRole("navigation", { name: "Main navigation" })
      .getByRole("button", { name: "Trust", exact: true })
      .click();
    await page
      .getByRole("button", { name: "Access and accounts", exact: true })
      .click();
    const panel = history(page);
    const summaries = panel.locator("summary");
    const initial =
      "Auxiliary check denied #31 · Lower bound · Evaluations 1 · Reuses 0";
    await expect(summaries).toHaveCount(25);
    await expect(summaries.last()).toContainText(initial);
    await expect(summaries.last()).toBeVisible();
    await expect(
      panel.getByText(/last saved totals are lower bounds/),
    ).toBeVisible();
    const nextPage = page.waitForRequest((request) => {
      const url = new URL(request.url());
      return (
        url.pathname === "/api/authorization/acme/decisions" &&
        url.searchParams.get("after") === "31"
      );
    });
    await panel.getByRole("button", { name: "Next page" }).click();
    await nextPage;

    await expect(summaries).toHaveCount(2);
    await expect(summaries).toContainText([
      "Count update for check #31 · Lower bound · Evaluations 1 · Reuses 359",
      "Count update for check #31 · Final total · Evaluations 1 · Reuses 359",
    ]);
    await expect(summaries.first()).not.toContainText("Final total");
    await expect(summaries.last()).not.toContainText("Lower bound");
    await expect(summaries.getByText("Denied", { exact: true })).toHaveCount(0);
    await expect(
      panel.getByRole("button", { name: "Next page" }),
    ).toBeDisabled();
    await summaries.last().click();
    const details = panel.locator("details[open] pre");
    await expect(details).toBeVisible();
    await expect(details).toContainText('"reuses": 0');
    await expect(details).toContainText('"total_reuses": 359');
    await expect(details).toContainText('"complete": true');

    await panel.getByRole("button", { name: "Previous page" }).click();
    await expect(summaries.last()).toContainText(initial);
    await expect(summaries.filter({ hasText: "Final total" })).toHaveCount(0);
  });

  test("leaves an update with a missing saved total unrecognized", async ({
    page,
  }) => {
    await member(page);
    // A partial payload must not turn a zero delta into a zero final total.
    const incomplete = {
      ...final,
      counts: { ...final.counts, total_reuses: undefined },
    };
    await serveHistory(page, acme, () => [first, update, incomplete]);
    await page.goto("/trust?view=authorization");
    const summaries = history(page).locator("summary");
    await expect(summaries).toHaveCount(3);
    await expect(summaries.nth(1)).toContainText(
      "Lower bound · Evaluations 1 · Reuses 359",
    );
    const unknown = summaries.last();
    await expect(unknown).toContainText("Unrecognized audit entry");
    await expect(unknown).toContainText("acme-drive-reader · node.administer");
    await expect(unknown).not.toContainText(
      /Final total|Lower bound|Evaluations|Reuses|Denied|Allowed/,
    );
  });

  test("a legacy response preserves verdicts and never promotes a lower bound to a final total", async ({
    page,
  }) => {
    await page.clock.install();
    await member(page);
    let legacy = false;
    await serveHistory(page, acme, () =>
      legacy ? [allowed, denial] : [allowed, first, update],
    );
    await page.goto("/trust?view=authorization");
    const summaries = history(page).locator("summary");
    await expect(summaries.last()).toContainText(
      "Lower bound · Evaluations 1 · Reuses 359",
    );

    // The same denied decision can arrive without count metadata on refresh.
    legacy = true;
    await page.clock.fastForward(5_100);
    await expect(summaries).toHaveCount(2);
    await expect(
      summaries.first().getByText("Allowed", { exact: true }),
    ).toBeVisible();
    await expect(
      summaries.last().getByText("Denied", { exact: true }),
    ).toBeVisible();
    await expect(summaries.last()).toContainText(
      "acme-drive-reader · node.administer",
    );
    await expect(
      summaries.filter({
        hasText: /Final total|Lower bound|Evaluations|Reuses|Unrecognized/,
      }),
    ).toHaveCount(0);
  });

  test("switching Tenant hides the previous audit details while the new history loads", async ({
    page,
  }) => {
    await member(page);
    // Keep the subject name and decision.read constant across the switch.
    // The selected Tenant alone determines which records may be shown.
    const beta = { id: "beta-mapping", tenant: "beta", subject: "alice" };
    const context = `mapping:${beta.tenant}:${beta.id}`;
    await page.route("**/auth/session", (route) =>
      route.fulfill({
        json: {
          id: "fixture-browser-session",
          deployment_administrator: false,
          mappings: [acme, beta],
        },
      }),
    );
    const { deployment, next_cursors } = fixture();
    await routeTenantActions(page, ["decision.read"], {
      tenant: beta.tenant,
      deployment: deployment.id,
    });
    await page.route(/\/api\/(session|state)(\?|$)/, (route) => {
      const request = route.request();
      if (request.headers()["x-aidash-context"] !== context)
        return route.fallback();
      const access = {
        kind: "subject",
        tenant: beta.tenant,
        subject: beta.subject,
      };
      if (new URL(request.url()).pathname === "/api/session")
        return route.fulfill({ json: { access, node_id: deployment.id } });
      return route.fulfill({
        json: {
          access,
          deployment,
          next_cursors,
          threads: [],
          tasks: [],
          runs: [],
          registry: [],
          events: [],
          artifacts: [],
          conversations: [],
          human_requests: [],
          installations: [],
          unconfirmed: [],
        },
      });
    });
    await serveHistory(page, acme, () => [first, update]);
    let release = () => {};
    const pending = new Promise<void>((resolve) => {
      release = resolve;
    });
    await serveHistory(page, beta, async () => {
      await pending;
      return [
        { ...allowed, tenant: "beta", subject: "beta-reviewer", sequence: 42 },
      ];
    });
    await page.goto("/trust?view=authorization");
    const panel = history(page);
    await panel.locator("summary").last().click();
    const openRecord = panel.locator("details[open] pre");
    await expect(openRecord).toBeVisible();
    await expect(openRecord).toContainText("acme-drive-reader");
    const oldReader = page.getByText("acme-drive-reader", { exact: false });
    const loading = page.waitForRequest(
      (request) =>
        new URL(request.url()).pathname ===
          "/api/authorization/beta/decisions" &&
        request.headers()["x-aidash-context"] === context,
    );
    try {
      await page
        .getByRole("button", { name: "Account settings", exact: true })
        .click();
      await page
        .getByRole("combobox", { name: "Choose the authority for this tab" })
        .selectOption(context);
      await loading;
      await expect(panel).toBeVisible();
      await expect(oldReader).toHaveCount(0);
      await expect(panel.locator("summary")).toHaveCount(0);
    } finally {
      release();
    }
    await expect(panel.locator("summary")).toHaveCount(1);
    await expect(panel.locator("summary")).toContainText(
      "beta-reviewer · node.use",
    );
    await expect(oldReader).toHaveCount(0);
    await expect(panel.locator("details[open]")).toHaveCount(0);
  });
});

test("cache diagnostics preserve unknown usage and send only submitted filters", async ({
  page,
}) => {
  await setup(page, {
    locale: "en-US",
    subject: true,
    tenantActions: ["budget.manage"],
  });
  await page.route("**/api/tenants/acme/administration", (route) =>
    route.fulfill({
      json: {
        tenant: "acme",
        actions: ["budget.manage"],
        assignable_groups: [],
        policy_revision: 1,
        model_call_usage: [],
      },
    }),
  );
  const requests: URLSearchParams[] = [];
  const run = "85a951ad-74c9-478a-8d6a-417413588ddc";
  // Two lost tokens put this just below target despite rounding to 99.99%.
  const observed = 19997 / 19999;
  const previous = {
    numerator: 19997,
    denominator: 19999,
    rate: observed,
    lower_bound: observed,
    upper_bound: observed,
    unknown: 0,
    verdict: "miss",
  };
  const rate = {
    numerator: 95000,
    denominator: 100000,
    rate: null,
    lower_bound: 95000 / 101000,
    upper_bound: 96000 / 101000,
    unknown: 1,
    verdict: "insufficient",
  };
  const group = {
    attempts: 3,
    diagnostics: 3,
    pre_dispatch_rejections: 0,
    coverage: 1,
    hit: rate,
    reuse: {
      ...rate,
      numerator: 0,
      denominator: 20000,
      rate: 0,
      unknown: 0,
      lower_bound: 0,
      upper_bound: 0,
      verdict: "miss",
    },
    preservation: {
      ...rate,
      numerator: 80,
      denominator: 80,
      rate: 1,
      unknown: 0,
      lower_bound: 1,
      upper_bound: 1,
      verdict: "pass",
    },
    causes: { compaction: 1, provider_miss: 1, unknown: 1 },
    lost_tokens: { compaction: 450 },
    unknown_loss: 0,
    uncertain_output_tokens: 20,
    summary_bytes: 10,
  };
  await page.route("**/api/tenants/acme/cache-diagnostics**", (route) => {
    requests.push(new URL(route.request().url()).searchParams);
    if (requests.length === 3)
      return route.fulfill({ status: 403, json: { error: "forbidden" } });
    return route.fulfill({
      json: {
        overall:
          requests.length === 1
            ? { ...group, previous_input: previous }
            : { ...group, uncertain_output_tokens: null, summary_bytes: null },
        by_purpose: { main: group },
        by_model: { "luna@1": { ...group, previous_input: previous } },
        by_agent: { reader: group },
        by_run: { [run]: group },
      },
    });
  });
  await page.goto("/trust?view=authorization");
  const panel = page
    .locator("section")
    .filter({
      has: page.getByRole("heading", { name: "Prompt cache", exact: true }),
    })
    .last();
  await expect(panel).toBeVisible();
  expect(requests).toHaveLength(0);
  await panel.getByRole("button", { name: "Show diagnostics" }).click();
  const hit = panel
    .getByRole("row")
    .filter({ hasText: "Cache hit rate" })
    .first();
  await expect(hit).toContainText("Insufficient evidence");
  await expect(hit).toContainText("94.06%");
  await expect(hit).toContainText("95.05%");
  const prior = panel
    .getByRole("row")
    .filter({ hasText: "Previous input" })
    .first();
  await expect(prior).toContainText("99.989999%");
  await expect(prior).toContainText("Miss");
  await expect(prior).toContainText("19,997 / 19,999 tokens");
  await expect(
    panel.getByRole("row").filter({ hasText: "luna@1" }),
  ).toContainText("99.989999% · Miss");
  await expect(hit).toContainText("95,000 / 100,000");
  await expect(panel).toContainText("Uncertain output tokens 20");
  await expect(panel).toContainText("Summary bytes 10");
  // The decision must be readable without scrolling past the token counts.
  const viewport = page.viewportSize();
  await page.setViewportSize({ width: 390, height: 844 });
  const decision = hit.getByRole("cell", {
    name: "Insufficient evidence",
    exact: true,
  });
  await expect
    .poll(() =>
      decision.evaluate((cell) => {
        const bounds = cell.getBoundingClientRect();
        return bounds.left >= 0 && bounds.right <= window.innerWidth;
      }),
    )
    .toBe(true);
  // Visible rates must stay next to their verdicts, including per-Run counts.
  for (const width of [320, 390, 768, 820, 1024]) {
    await page.setViewportSize({ width, height: 844 });
    const cells = panel.getByRole("cell");
    await expect
      .poll(() =>
        cells.evaluateAll((entries) =>
          entries.every((cell) => {
            const box = cell.getBoundingClientRect();
            const container = cell.closest("table")?.parentElement;
            return (
              container !== undefined &&
              container !== null &&
              container.scrollWidth <= container.clientWidth + 1 &&
              box.width > 0 &&
              box.left >= 0 &&
              box.right <= window.innerWidth &&
              cell.scrollWidth <= cell.clientWidth + 1
            );
          }),
        ),
      )
      .toBe(true);
  }
  if (viewport) await page.setViewportSize(viewport);
  await expect(
    panel.getByRole("row").filter({ hasText: "Prefix reuse" }).first(),
  ).toContainText("0%");
  await expect(panel.getByText("luna@1", { exact: true })).toBeVisible();
  await expect(panel.getByText("450", { exact: true }).first()).toBeVisible();
  await panel.getByLabel("Model ID").fill("luna");
  await panel.getByLabel("Version").fill("1");
  await panel.getByLabel("Agent ID").fill("reader");
  await panel.getByLabel("Run ID").fill(run);
  await panel.getByLabel("Purpose", { exact: true }).selectOption("main");
  await panel.getByLabel("From (UTC)").fill("2026-12-10");
  await panel.getByLabel("Through (UTC)").fill("2026-12-12");
  expect(requests).toHaveLength(1);
  const apply = panel.getByRole("button", { name: "Apply filters" });
  await apply.click();
  await expect.poll(() => requests.length).toBe(2);
  expect(Object.fromEntries(requests[1])).toEqual({
    model: "luna",
    version: "1",
    agent: "reader",
    run,
    purpose: "main",
    from: "2026-12-10",
    through: "2026-12-12",
  });
  await expect(panel).toContainText("Uncertain output tokens Unavailable");
  await expect(panel).toContainText("Summary bytes Unavailable");
  await expect(prior).toContainText("Unavailable");
  await expect(prior).not.toContainText("99.989999%");
  await panel.getByLabel("Model ID").fill("denied");
  await apply.click();
  await expect(panel.getByRole("alert")).toBeVisible();
  await expect(panel.getByText("luna@1", { exact: true })).toHaveCount(0);
});
