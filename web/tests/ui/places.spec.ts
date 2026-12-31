/** Tenants and Workspaces: getting in, moving around, people and the end. */
import type { Page } from "@playwright/test";
import { invitationToken, restrictedId } from "../furnished-world.ts";
import {
  administrator,
  duty,
  member,
  message,
  personalId,
  personalTenant,
  sharedId,
  sharedTenant,
  task,
} from "../workspace-data.ts";
import { catchUp, expect, sentTo, test } from "../workspace-fixture.ts";
import { signInAs } from "../workspace-server.ts";

const settings = (query = "") => `/t/${sharedTenant}/settings${query}`;
const dialog = (page: Page, name: string) => page.getByRole("dialog", { name });
const switcher = (page: Page) =>
  page.getByRole("button", { name: /^Change Workspace/ });
/** Opens a Workspace the way a person does. */
const moveTo = async (page: Page, name: RegExp) => {
  await switcher(page).click();
  await page.getByRole("dialog").getByRole("link", { name }).click();
};

test.describe("signing in", () => {
  test.use({ leavesFor: "id.example.test" });

  test("comes back to the address that asked for it", async ({
    page,
    world,
  }) => {
    world.session = null;
    await page.route("https://id.example.test/**", (route) =>
      route.fulfill({
        contentType: "text/html",
        body: "<title>Identity provider</title>",
      }),
    );
    const asked = `/w/${sharedId}/library?kind=memory`;
    await page.goto(asked);
    await expect(
      page.getByRole("heading", { name: "Sign in to Aidash" }),
    ).toBeVisible();
    await page.getByRole("button", { name: "Sign in" }).click();
    await expect(page).toHaveTitle("Identity provider");
    expect(world.requests).toEqual([
      { route: "POST /auth/oidc/start", body: { return_to: asked } },
    ]);
  });
});

test("a session that ends closes everything it had open", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].tasks.push({ ...task(), goals: [], runs: [] });
  await page.goto(`/w/${sharedId}/tasks`);
  await expect(page.getByText("Compare three papers")).toBeVisible();
  world.session = null;
  await catchUp(page);
  await expect(page.getByText(/Your session has expired/)).toBeVisible();
  await expect(page.getByText("Compare three papers")).toHaveCount(0);
});

test("the first visit opens a person's own Workspace, a later one the last used", async ({
  page,
}) => {
  await page.goto("/");
  await expect(page).toHaveURL(`/w/${personalId}/tasks`);
  await moveTo(page, /^Research/);
  await expect(page).toHaveURL(`/w/${sharedId}/tasks`);
  await expect(switcher(page)).toHaveAccessibleName(/Kestrel Lab \/ Research$/);
  await page.goto("/");
  await expect(page).toHaveURL(`/w/${sharedId}/tasks`);
});

test("moving on shows one Workspace's work and none of the other's", async ({
  page,
  world,
}) => {
  world.shelves[personalId].tasks.push({
    ...task({ title: "Plan my holiday", workspace_id: personalId }),
    goals: [],
    runs: [],
  });
  world.shelves[sharedId].tasks.push({ ...task(), goals: [], runs: [] });
  await page.goto(`/w/${personalId}/tasks`);
  await expect(page.getByText("Plan my holiday")).toBeVisible();
  await expect(page.getByText("Compare three papers")).toHaveCount(0);
  await page.goto(`/w/${personalId}/tasks?new=true`);
  await page.getByLabel("Describe your Goal").fill("Only for me");
  await page.keyboard.press("Escape");
  await moveTo(page, /^Research/);
  await expect(page.getByText("Compare three papers")).toBeVisible();
  await expect(page.getByText("Plan my holiday")).toHaveCount(0);
  // A draft written in one Workspace stays there too.
  await page.getByRole("link", { name: "New Task" }).first().click();
  await expect(page.getByLabel("Describe your Goal")).toHaveValue("");
});

test("someone who is no Member learns nothing about a place", async ({
  page,
  world,
}) => {
  world.shelves[personalId].messages.push(message({ body: "A secret" }));
  signInAs(world, member);
  await page.goto(`/w/${personalId}/tasks`);
  await expect(
    page.getByRole("heading", { name: "Workspace unavailable" }),
  ).toBeVisible();
  await expect(page.getByText("Aki")).toHaveCount(0);
  await page.goto(`/t/${personalTenant}/settings`);
  await expect(
    page.getByRole("heading", { name: "Tenant unavailable" }),
  ).toBeVisible();
  await expect(page.getByText("Aki")).toHaveCount(0);
  await page.getByRole("link", { name: "Switch Workspace" }).click();
  await expect(page).toHaveURL(/\/w\/[^/]+\/tasks$/);
});

test.describe("one person alone", () => {
  test.use({ start: "personal" });

  test("starts to work with others from the account menu", async ({
    page,
    world,
  }) => {
    await page.goto(`/w/${personalId}/tasks`);
    await page.getByRole("button", { name: "Account" }).last().click();
    await page.getByRole("button", { name: "Collaborate with a team" }).click();
    const form = dialog(page, "Create Shared Tenant");
    await form.getByLabel("Name").fill("Reading group");
    await form.getByRole("button", { name: "Create Tenant" }).click();
    await expect(form).toBeHidden();
    await expect(page).toHaveURL(/\/w\/[^/]+\/tasks$/);
    await expect(switcher(page)).toHaveAccessibleName(/Reading group/);
    expect(world.requests).toEqual([
      {
        route: "POST /api/tenants",
        body: { label: "Reading group" },
      },
    ]);
    // Nobody's subscription pays for others, so it needs a key of its own.
    await page.getByLabel("Describe your Goal").fill("Read one book");
    await page.getByRole("button", { name: "Launch Task" }).click();
    await expect(page.locator("#main")).toContainText(
      "Personal subscriptions are never used.",
    );
  });

  test("makes another Workspace, which learns unless told not to", async ({
    page,
    world,
  }) => {
    await page.goto(`/t/${personalTenant}/settings`);
    await expect(page.getByRole("heading", { name: "Members" })).toHaveCount(0);
    await expect(page.getByRole("button", { name: /^Delete/ })).toHaveCount(0);
    await page.getByRole("button", { name: "Create Workspace" }).click();
    const form = dialog(page, "Create Workspace");
    await expect(form.getByRole("radio")).toHaveCount(0);
    await expect(
      form.getByLabel("Enable Dreaming on completed Tasks"),
    ).toBeChecked();
    await form.getByLabel("Name").fill("Taxes");
    await form.getByRole("button", { name: "Create Workspace" }).click();
    await expect(switcher(page)).toHaveAccessibleName(/Taxes$/);
    expect(world.requests).toEqual([
      {
        route: "POST /api/tenants/:tenant/workspaces",
        body: { label: "Taxes", dreaming_enabled: true },
      },
    ]);
  });
});

test("a new Workspace of a Shared Tenant can be for a few, and learns nothing by itself", async ({
  page,
  world,
}) => {
  await page.goto(settings());
  await page.getByRole("button", { name: "Create Workspace" }).click();
  const form = dialog(page, "Create Workspace");
  await expect(
    form.getByLabel("Enable Dreaming on completed Tasks"),
  ).not.toBeChecked();
  await form.getByLabel("Name").fill("Payroll");
  await form.getByRole("radio", { name: /^Restricted/ }).check();
  await form.getByRole("button", { name: "Create Workspace" }).click();
  // Whoever makes it is in it, without a page that asks to join.
  await expect(switcher(page)).toHaveAccessibleName(/Payroll$/);
  await expect(page.locator("#main h1")).toHaveText("Tasks");
  expect(world.requests).toEqual([
    {
      route: "POST /api/tenants/:tenant/workspaces",
      body: {
        label: "Payroll",
        access_mode: "restricted",
        dreaming_enabled: false,
      },
    },
  ]);
});

test.describe("a Restricted Workspace", () => {
  test.use({ start: "furnished" });

  test("opens to an administrator only by joining, which says what it opens", async ({
    page,
    world,
  }) => {
    world.shelves[restrictedId].tasks.push({
      ...task({ title: "Review of Ren", workspace_id: restrictedId }),
      goals: [],
      runs: [],
    });
    await page.goto(`/w/${restrictedId}/tasks`);
    const main = page.locator("#main");
    await expect(
      main.getByRole("heading", { name: "Membership required" }),
    ).toBeVisible();
    await expect(page.getByText("Review of Ren")).toHaveCount(0);
    for (const part of ["tasks", "memory", "files"])
      expect(
        world.reads.get(`GET /api/workspaces/:ws/${part}`) ?? 0,
        `${part} of a Workspace that is not joined`,
      ).toBe(0);
    const join = main.getByRole("button", { name: "Join Workspace" });
    await expect(join).toBeDisabled();
    await main
      .getByLabel(
        /joining grants me read access to all existing Tasks, Artifacts, and Memory notes/,
      )
      .check();
    await join.click();
    await expect(page.getByText("Review of Ren")).toBeVisible();
    expect(world.requests).toEqual([
      {
        route: "POST /api/workspaces/:ws/join",
        body: { history_disclosure_accepted: true },
      },
    ]);
  });

  test("does not exist for a Member who was not added", async ({
    page,
    world,
  }) => {
    world.shelves[restrictedId].joined = [];
    signInAs(world, member);
    await page.goto(`/w/${sharedId}/tasks`);
    await switcher(page).click();
    await expect(page.getByRole("link", { name: /^Research/ })).toBeVisible();
    await expect(page.getByText("Peer review")).toHaveCount(0);
    await page.goto(`/w/${restrictedId}/tasks`);
    await expect(
      page.getByRole("heading", { name: "Workspace unavailable" }),
    ).toBeVisible();
    await expect(page.getByText("Peer review")).toHaveCount(0);
  });

  test("takes people in one by one and lets them go", async ({
    page,
    world,
  }) => {
    await page.goto(settings(`?workspace=${restrictedId}`));
    const row = page
      .getByRole("article")
      .filter({ has: page.getByRole("button", { name: "Peer review" }) });
    await row.getByRole("button", { name: "Add member" }).click();
    const form = dialog(page, "Add Member to Workspace");
    // Oneself joins on a page of its own, and Ren is in it already.
    await expect(
      form.getByLabel("Member", { exact: true }).getByRole("option"),
    ).toHaveText(["Select a Tenant Member", "Mio"]);
    await form.getByLabel("Member", { exact: true }).selectOption("Mio");
    const add = form.getByRole("button", { name: "Add member" });
    await expect(add).toBeDisabled();
    await form.getByLabel(/^I acknowledge that this person/).check();
    await add.click();
    await expect(form).toBeHidden();
    await row.getByRole("button", { name: "Remove Ren" }).click();
    const confirm = dialog(page, "Remove Ren");
    await expect(confirm).toContainText("Tenant membership is unaffected.");
    await confirm
      .getByRole("button", { name: "Remove from Workspace" })
      .click();
    await expect(row.getByRole("button", { name: "Remove Ren" })).toHaveCount(
      0,
    );
    expect(world.shelves[restrictedId].joined).toEqual([administrator]);
    expect(sentTo(world, "POST /api/workspaces/:ws/members")).toEqual([
      { identity_id: administrator, history_disclosure_accepted: true },
    ]);
  });

  test("becomes Open only through someone in it who agrees to show its past", async ({
    page,
    world,
  }) => {
    const address = settings(`?workspace=${restrictedId}`);
    await page.goto(address);
    await expect(
      page.getByText(
        /^Only an Administrator who is already a Member of this Workspace/,
      ),
    ).toBeVisible();
    await expect(page.getByRole("radio", { name: /^Open/ })).toBeDisabled();
    world.shelves[restrictedId].joined.push(world.session!.identity_id);
    await page.reload();
    await page.getByRole("radio", { name: /^Open/ }).check();
    const save = page.getByRole("button", { name: "Update access" });
    await expect(save).toBeDisabled();
    await page.getByLabel(/^I acknowledge that opening this Workspace/).check();
    await save.click();
    await expect(save).toHaveCount(0);
    expect(world.requests).toEqual([
      {
        route: "PATCH /api/workspaces/:ws",
        body: { access_mode: "open", history_disclosure_accepted: true },
      },
    ]);
  });
});

test.describe("people", () => {
  test.use({ start: "furnished" });

  test("both sides of an invitation confirm what opens up", async ({
    page,
    world,
  }) => {
    const members = () => world.registries[sharedTenant].members;
    world.registries[sharedTenant].members = members().filter(
      ({ identity_id }) => identity_id !== member,
    );
    world.shelves[restrictedId].joined = [];
    await page.goto(settings());
    await page.getByRole("button", { name: "Invite member" }).click();
    const invite = dialog(page, "Invite to Tenant");
    // Nobody is invited as an Owner.
    await expect(
      invite.getByLabel("Assigned role").getByRole("option"),
    ).toHaveText(["Member", "Administrator"]);
    await invite.getByLabel("Peer review").check();
    const create = invite.getByRole("button", { name: "Generate invitation" });
    await expect(create).toBeDisabled();
    await invite.getByLabel(/^I acknowledge that this person/).check();
    await create.click();
    const link = invite.getByRole("textbox", {
      name: "Share this invitation link",
    });
    await expect(link).toHaveValue(/\/invitations\/invitation-\d+$/);
    const address = new URL(await link.inputValue()).pathname;
    expect(world.requests).toEqual([
      {
        route: "POST /api/tenants/:tenant/invitations",
        body: {
          role: "member",
          workspace_ids: [restrictedId],
          history_disclosure_accepted: true,
        },
      },
    ]);

    signInAs(world, member);
    await page.goto(address);
    await expect(
      page.getByRole("heading", { name: "Join Kestrel Lab" }),
    ).toBeVisible();
    await expect(page.locator("body")).toContainText("Invited by Aki.");
    await expect(page.locator("dd")).toContainText(["Member", "Peer review"]);
    const join = page.getByRole("button", { name: "Accept & join" });
    await expect(join).toBeDisabled();
    await page.getByRole("checkbox").check();
    await join.click();
    await expect(page).toHaveURL(`/w/${restrictedId}/tasks`);
    expect(members().map(({ identity_id }) => identity_id)).toContain(member);
    expect(sentTo(world, "POST /api/invitations/:token/accept")).toEqual([
      { history_disclosure_accepted: true },
    ]);

    // It works once.
    await page.goto(address);
    await expect(page.getByText("Invitation unavailable")).toBeVisible();
  });

  test("an invitation can wait", async ({ page, world }) => {
    signInAs(world, member);
    world.registries[sharedTenant].members = [];
    await page.goto(`/invitations/${invitationToken}`);
    await page.getByRole("button", { name: "Not now" }).click();
    await expect(page).toHaveURL(/\/w\/[^/]+\/tasks$/);
    expect(world.requests).toEqual([]);
  });

  test("only an Owner gives roles, and one Owner stays", async ({
    page,
    world,
  }) => {
    await page.goto(settings());
    const own = page.getByLabel("Role for Aki");
    await expect(own).toBeDisabled();
    await page.getByLabel("Role for Mio").selectOption("Owner");
    // With a second Owner, the first may step down.
    await expect(own).toBeEnabled();
    await own.selectOption("Member");
    await expect(own).toHaveCount(0);
    await expect(
      page.getByRole("button", { name: "Delete Tenant" }),
    ).toHaveCount(0);
    await expect(
      page.getByRole("button", { name: "Invite member" }),
    ).toHaveCount(0);
    expect(sentTo(world, "PATCH /api/tenants/:tenant/members/:member")).toEqual(
      [{ role: "owner" }, { role: "member" }],
    );
  });

  test("an administrator keeps the people, but neither roles nor the Tenant", async ({
    page,
    world,
  }) => {
    signInAs(world, administrator);
    await page.goto(settings());
    await expect(page.getByText("Mio (you)")).toBeVisible();
    await expect(page.getByLabel(/^Role of/)).toHaveCount(0);
    for (const [name, count] of [
      ["Remove Ren", 1],
      ["Remove Aki", 0],
      ["Leave Kestrel Lab", 1],
      ["Delete Tenant", 0],
    ] as const)
      await expect(page.getByRole("button", { name })).toHaveCount(count);
    await page.getByRole("button", { name: "Invite member" }).click();
    await expect(
      dialog(page, "Invite to Tenant").getByRole("option", {
        name: "Administrator",
      }),
    ).toHaveCount(0);
  });

  test("a Member reads who is here and can leave", async ({ page, world }) => {
    signInAs(world, member);
    await page.goto(settings());
    await expect(page.getByText("Ren (you)")).toBeVisible();
    await expect(page.getByLabel("Tenant name")).toHaveCount(0);
    for (const name of ["Invite member", "Create Workspace", "Remove Mio"])
      await expect(page.getByRole("button", { name })).toHaveCount(0);
    await page.getByRole("button", { name: "Leave Kestrel Lab" }).click();
    await dialog(page, "Leave Kestrel Lab")
      .getByRole("button", { name: "Leave Tenant" })
      .click();
    await expect(page).toHaveURL(/\/w\/[^/]+\/tasks$/);
    await expect(page.getByText("Kestrel Lab")).toHaveCount(0);
  });
});

test("removing a Member says that their Duties stop, and stops them", async ({
  page,
  world,
}) => {
  world.shelves[sharedId].duties.push(
    duty({ requester_identity_id: member, status: "enabled" }),
  );
  await page.goto(settings());
  await page.getByRole("button", { name: "Remove Ren" }).click();
  const confirm = dialog(page, "Remove Ren");
  await expect(confirm).toContainText(
    "Duties requested by this member will pause until reassigned.",
  );
  await confirm.getByRole("button", { name: "Remove member" }).click();
  await expect(confirm).toBeHidden();
  await expect(page.getByRole("button", { name: "Remove Ren" })).toHaveCount(0);
  await page.goto(`/w/${sharedId}/duties`);
  await expect(page.getByRole("article")).toContainText("Weekly reading list");
  await expect(
    page.getByRole("button", { name: /^Take ownership/ }).first(),
  ).toBeVisible();
});

test("names change where they are set", async ({ page }) => {
  await page.goto(settings(`?workspace=${sharedId}`));
  await page.getByLabel("Workspace name").fill("Reading");
  await page
    .getByRole("article")
    .getByRole("button", { name: "Save", exact: true })
    .first()
    .click();
  await expect(page.getByRole("link", { name: "Open Reading" })).toBeVisible();
  await page.getByLabel("Tenant name").fill("Heron Lab");
  await page.getByRole("button", { name: "Save", exact: true }).first().click();
  await expect(page.locator("#main h2").first()).toHaveText("Heron Lab");
});

test("an administrator decides where the tools of a Workspace connect", async ({
  page,
  world,
}) => {
  await page.goto(settings(`?workspace=${sharedId}`));
  const form = page.getByRole("group", { name: "Outbound network" });
  const policy = form.getByLabel("Connection policy");
  const save = form.getByRole("button", { name: "Save", exact: true });
  const saved = () =>
    world.workspaces.find(({ id }) => id === sharedId)?.network;
  await expect(policy).toHaveValue("all");
  await expect(save).toBeDisabled();

  await policy.selectOption("Allow listed hosts only");
  await save.click();
  await expect(form.getByRole("alert")).toHaveText(
    'Enter at least one host, or choose "Block all outbound connections".',
  );
  const hosts = form.getByLabel("Allowed hosts");
  await hosts.fill("https://example.com/");
  await save.click();
  await expect(form.getByRole("alert")).toHaveText(
    '"https://example.com/" is not a valid hostname or *.domain wildcard.',
  );
  expect(saved()).toEqual({ allow_all: true, hosts: [] });
  await hosts.fill("*.Example.com");
  await form
    .getByRole("button", { name: "Add standard package registries" })
    .click();
  await expect(hosts).toHaveValue(/^\*\.example\.com\n[^]*pypi\.org/);
  await save.click();
  await expect.poll(() => saved()?.hosts[0]).toBe("*.example.com");
  expect(saved()?.allow_all).toBe(false);
  await page.reload();
  await expect(hosts).toHaveValue(/pypi\.org/);

  await policy.selectOption("Block all outbound connections");
  await expect(hosts).toBeHidden();
  await save.click();
  await expect.poll(saved).toEqual({ allow_all: false, hosts: [] });
  await page.reload();
  await expect(policy).toHaveValue("none");
});

test.describe("the only Workspace of one person", () => {
  test.use({ start: "personal" });

  test("has its connection policy beside its name", async ({ page, world }) => {
    await page.goto(`/t/${personalTenant}/settings`);
    const form = page.getByRole("group", { name: "Outbound network" });
    await form
      .getByLabel("Connection policy")
      .selectOption("Block all outbound connections");
    await form.getByRole("button", { name: "Save", exact: true }).click();
    await expect
      .poll(() => world.workspaces[0].network)
      .toEqual({ allow_all: false, hosts: [] });
  });
});

test.describe("the end of a place", () => {
  test.use({ start: "furnished" });

  test("takes its name, typed out", async ({ page, world }) => {
    await page.goto(settings(`?workspace=${sharedId}`));
    await page.getByRole("button", { name: "Delete Workspace" }).click();
    const workspace = dialog(page, "Delete Research");
    const remove = workspace.getByRole("button", {
      name: "Permanently delete",
    });
    const typed = workspace.getByLabel(
      "Enter the Workspace name to confirm deletion",
    );
    await typed.fill("research");
    await expect(remove).toBeDisabled();
    await typed.fill("Research");
    await remove.click();
    await expect(workspace).toBeHidden();
    expect(world.workspaces.map(({ id }) => id)).not.toContain(sharedId);

    await page.goto(settings());
    // A Tenant keeps its last Workspace.
    await page.getByRole("button", { name: "Peer review" }).click();
    await expect(page.getByLabel("Workspace name")).toBeVisible();
    await expect(
      page.getByRole("button", { name: "Delete Workspace" }),
    ).toHaveCount(0);
    await page.getByRole("button", { name: "Delete Tenant" }).click();
    const tenant = dialog(page, "Delete Kestrel Lab");
    await tenant
      .getByLabel("Enter the Tenant name to confirm deletion")
      .fill("Kestrel Lab");
    await tenant.getByRole("button", { name: "Permanently delete" }).click();
    await expect(page).toHaveURL(/\/w\/[^/]+\/tasks$/);
    expect(world.tenants.map(({ id }) => id)).not.toContain(sharedTenant);
  });
});
