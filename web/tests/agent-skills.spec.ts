import { readFile } from "node:fs/promises";
import { test, expect, type Page } from "@playwright/test";
import { installBearerDashboard } from "./auth-fixture";
import {
  routeRegistryVersions,
  routeTenantActions,
  tenantSubject,
} from "./registry-fixture";

async function setup(page: Page, models?: Record<string, unknown>[]) {
  const errors: string[] = [];
  const uploads = new Map<string, number>();
  page.on("pageerror", (error) => errors.push(error.message));
  await installBearerDashboard(page, "fixture-token", {
    tenant: tenantSubject.tenant,
    name: tenantSubject.subject,
  });
  await page.addInitScript(() => {
    localStorage.setItem("aidash-locale", "ja-JP");
  });
  await page.route("**/api/**", async (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path === "/api/events/stream") {
      await route.abort();
    } else if (path === "/api/uploads" && route.request().method() === "POST") {
      const location = `/api/uploads/00000000-0000-4000-8000-${String(uploads.size + 1).padStart(12, "0")}`;
      uploads.set(location, 0);
      await route.fulfill({
        status: 201,
        headers: { Location: location, "Tus-Resumable": "1.0.0" },
      });
    } else if (uploads.has(path) && route.request().method() === "PATCH") {
      const offset = uploads.get(path)!;
      expect(Number(route.request().headers()["upload-offset"])).toBe(offset);
      const received = offset + (route.request().postDataBuffer()?.length ?? 0);
      uploads.set(path, received);
      await route.fulfill({
        status: 204,
        headers: {
          "Upload-Offset": String(received),
          "Tus-Resumable": "1.0.0",
        },
      });
    } else if (path.endsWith("/documents")) {
      await route.fulfill({
        json: { documents: [], extracting: 0, cancelled: 0 },
      });
    } else if (path === "/api/session") {
      await route.fulfill({
        json: {
          access: tenantSubject,
          node_id: "aidash://test",
        },
      });
    } else if (path === "/api/state") {
      await route.fulfill({
        json: {
          access: tenantSubject,
          deployment: {
            id: "aidash://test",
            endpoint: "http://localhost",
            protocol_version: "0.1",
            key: null,
          },
          registry: [
            ...(models ?? [
              {
                id: "model",
                version: "1.0.0",
                kind: "model",
                name: { en: "Model" },
                description: { en: "Model" },
                capabilities: [],
                languages: [],
                tags: [],
                config: {},
              },
            ]),
            {
              id: "fixture-cluster",
              version: "1.0.0",
              kind: "cluster",
              name: { en: "Fixture cluster" },
              description: { en: "Coordination fixture" },
              config: {},
            },
            ...["1.0.0", "2.0.0"].map((version) => ({
              id: "research-skill",
              version,
              kind: "skill",
              name: { en: "Research skill" },
              description: { en: "Instructions" },
              capabilities: [],
              languages: [],
              tags: [],
              config: { instructions: "Research carefully" },
            })),
          ],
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
    } else if (path === "/api/discover") {
      await route.fulfill({ json: { agents: [], errors: [] } });
    } else if (
      (path === "/api/registry" || path === "/api/agents/personal") &&
      route.request().method() === "POST"
    ) {
      await route.fulfill({
        json:
          path === "/api/agents/personal"
            ? { ...route.request().postDataJSON().entry, id: "personal-agent" }
            : route.request().postDataJSON(),
      });
    } else {
      await route.fulfill({ json: [] });
    }
  });
  await routeTenantActions(page, ["registry.create"], {
    deployment: "aidash://test",
  });
  await routeRegistryVersions(page, () => []);
  return errors;
}

test("registers an agent with selected versioned skills", async ({ page }) => {
  const errors = await setup(page);
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("エンティティの種類").selectOption("agent");
  await expect(dialog.getByLabel("エンティティID")).toHaveCount(0);
  await dialog.getByLabel("名前").fill("Skilled agent");
  await dialog.getByText("詳細設定（deferred@1）").click();
  await dialog.getByLabel("読み込み予算").selectOption("deferred@1");
  await dialog.getByLabel("スキーマ（バイト）").fill("20000");
  await dialog.getByLabel("説明").fill("Uses selected skill versions");
  await dialog.locator('[name="model"]').selectOption("model@1.0.0");
  await expect(dialog.locator('[name="instructions"]')).not.toHaveAttribute(
    "required",
    "",
  );
  for (const name of ["skill_asset_read"])
    await dialog.getByLabel(name, { exact: true }).uncheck();
  await dialog
    .getByLabel("追加するもの")
    .selectOption("skill:research-skill@2.0.0");
  await dialog
    .getByRole("button", { name: "このエージェントに追加", exact: true })
    .click();
  await expect(
    dialog.getByText("skill: aidash://test/research-skill@1.0.0", {
      exact: true,
    }),
  ).toHaveCount(0);
  for (const name of ["skill_asset_read"]) {
    await expect(dialog.getByLabel(name, { exact: true })).toBeChecked();
    await expect(dialog.getByLabel(name, { exact: true })).toBeDisabled();
  }
  for (const name of ["task_create", "task_delegate", "agent_discover"])
    await dialog.getByLabel(name, { exact: true }).uncheck();
  await dialog.getByLabel("調整役として使う", { exact: true }).check();
  for (const name of ["task_create", "task_delegate", "agent_discover"]) {
    await expect(dialog.getByLabel(name, { exact: true })).toBeChecked();
    await expect(dialog.getByLabel(name, { exact: true })).toBeDisabled();
  }
  await dialog.getByLabel("調整役として使う", { exact: true }).uncheck();
  await expect(
    dialog.getByLabel("task_delegate", { exact: true }),
  ).toBeEnabled();
  await expect(dialog.getByLabel("memory_write", { exact: true })).toHaveCount(
    0,
  );
  for (const name of ["memory_lookup", "memory_edit"])
    await dialog.getByLabel(name, { exact: true }).uncheck();
  const submitted = page.waitForRequest(
    (request) =>
      new URL(request.url()).pathname === "/api/registry" &&
      request.method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  expect((await submitted).postDataJSON().config).toMatchObject({
    exposure: { version: "deferred@1", schema_bytes: 20000 },
    model: { id: "model", version: "1.0.0" },
    bindings: [
      {
        kind: "skill",
        exposure: "eager",
        target: {
          registry_deployment: "aidash://test",
          id: "research-skill",
          version: "2.0.0",
        },
        narrow: {},
      },
    ],
    remove_default: ["memory_lookup", "memory_edit"],
    instructions: "",
  });
  await expect(dialog).not.toBeVisible();
  expect(errors).toEqual([]);
});

function pdfFixture(): Buffer {
  const stream = "BT /F1 12 Tf 72 720 Td (Private PDF reference) Tj ET";
  const objects = [
    "<< /Type /Catalog /Pages 2 0 R >>",
    "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    `<< /Length ${stream.length} >>\nstream\n${stream}\nendstream`,
  ];
  let pdf = "%PDF-1.4\n";
  const offsets = [0];
  objects.forEach((object, index) => {
    offsets.push(Buffer.byteLength(pdf));
    pdf += `${index + 1} 0 obj\n${object}\nendobj\n`;
  });
  const xref = Buffer.byteLength(pdf);
  pdf += `xref\n0 6\n0000000000 65535 f \n${offsets
    .slice(1)
    .map((n) => `${String(n).padStart(10, "0")} 00000 n \n`)
    .join("")}trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n${xref}\n%%EOF`;
  return Buffer.from(pdf);
}

test("uploads PDF and Excel originals and follows extraction through cancel and retry", async ({
  page,
}) => {
  const errors = await setup(page);
  let state = "extracting";
  const actions: string[] = [];
  await page.route(
    /\/api\/agents\/personal\/personal-agent\/1\.0\.0\/documents(?:\/0\/(?:cancel|retry))?$/,
    async (route) => {
      const action = new URL(route.request().url()).pathname.split("/").pop();
      if (action !== "documents") {
        expect(route.request().method()).toBe("POST");
        expect(route.request().url()).toContain("/documents/0/");
        actions.push(action!);
        state = action === "cancel" ? "cancelled" : "ready";
      }
      await route.fulfill({
        json: {
          extracting: Number(state === "extracting"),
          cancelled: Number(state === "cancelled"),
          documents: [
            {
              id: 0,
              name: "private.pdf",
              media_type: "application/pdf",
              state,
              reason: state === "extracting" ? "runner unavailable" : null,
              retry_at: state === "extracting" ? "2030-01-01T08:00:00Z" : null,
              cancellable: state === "extracting",
              retriable: state !== "ready",
              pages: 1,
              pages_without_text: [],
              skipped_pages: [],
            },
            {
              id: 1,
              name: "budget.xlsx",
              media_type:
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
              state: "ready",
              cancellable: false,
              retriable: false,
              pages_without_text: [],
              skipped_pages: [],
            },
          ],
        },
      });
    },
  );
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("エンティティの種類").selectOption("agent");
  await dialog.getByLabel("名前").fill("Personal agent");
  await dialog.getByLabel("説明").fill("Personal documents");
  await dialog.locator('[name="model"]').selectOption("model@1.0.0");
  await dialog
    .getByLabel("追加するもの")
    .selectOption("skill:research-skill@2.0.0");
  await dialog
    .getByRole("button", { name: "このエージェントに追加", exact: true })
    .click();
  await dialog.getByLabel("参考資料を追加").setInputFiles([
    { name: "private.pdf", mimeType: "application/pdf", buffer: pdfFixture() },
    {
      name: "budget.xlsx",
      mimeType:
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
      buffer: await readFile(
        new URL("../../tests/fixtures/core-references.xlsx", import.meta.url),
      ),
    },
  ]);
  await expect(dialog.getByText("private.pdf", { exact: true })).toBeVisible();
  await expect(dialog.getByText("budget.xlsx", { exact: true })).toBeVisible();

  const sent = page.waitForRequest(
    (r) => new URL(r.url()).pathname === "/api/agents/personal",
  );
  await dialog
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const input = (await sent).postDataJSON();
  expect(
    input.documents.map(
      (doc: { name: string; text: string; upload_id: string }) => [
        doc.name,
        doc.text,
        doc.upload_id,
      ],
    ),
  ).toEqual([
    ["private.pdf", "", "00000000-0000-4000-8000-000000000001"],
    ["budget.xlsx", "", "00000000-0000-4000-8000-000000000002"],
  ]);
  await expect(dialog.getByText(/runner unavailable/)).toBeVisible();
  await dialog.getByRole("button", { name: "取り消す", exact: true }).click();
  await expect(dialog.getByText(/再試行するまで/)).toBeVisible();
  await dialog.getByRole("button", { name: "今すぐ再試行" }).click();
  await expect(
    dialog.getByText("すべての資料の抽出が終わりました。"),
  ).toBeVisible();
  expect(actions).toEqual(["cancel", "retry"]);
  expect(errors).toEqual([]);
});

test("uploads a reference image with its pinned image embedding", async ({
  page,
}) => {
  const base = {
    version: "1.0.0",
    capabilities: [],
    languages: [],
    tags: [],
    skills: [],
    schema: {},
    description: { en: "Fixture" },
  };
  const errors = await setup(page, [
    { ...base, id: "model", kind: "model", name: { en: "Model" }, config: {} },
    {
      ...base,
      id: "images",
      kind: "embedding",
      name: { en: "Image embedding" },
      config: { inputs: ["text", "image"] },
    },
  ]);
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("エンティティの種類").selectOption("agent");
  await dialog.getByLabel("名前").fill("Image reference agent");
  await dialog.getByLabel("説明").fill("Find reference images");
  await dialog.locator('[name="model"]').selectOption("model@1.0.0");
  await dialog.locator('[name="instructions"]').fill("Find reference images.");
  await dialog.getByLabel("参考資料を追加").setInputFiles({
    name: "chart.png",
    mimeType: "image/png",
    buffer: Buffer.from("89504e470d0a1a0a", "hex"),
  });
  await expect(dialog.getByText("chart.png", { exact: true })).toBeVisible();
  await dialog
    .getByLabel("参照画像の埋め込みモデル")
    .selectOption("images@1.0.0");
  const sent = page.waitForRequest(
    (request) => new URL(request.url()).pathname === "/api/agents/personal",
  );
  await dialog
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const input = (await sent).postDataJSON();
  expect(input.entry.config.reference_embedding).toEqual({
    id: "images",
    version: "1.0.0",
  });
  expect(input.documents).toEqual([
    {
      name: "chart.png",
      media_type: "image/png",
      text: "",
      upload_id: "00000000-0000-4000-8000-000000000001",
    },
  ]);
  expect(JSON.stringify(input.entry)).not.toContain("iVBORw0KGgo=");
  expect(errors).toEqual([]);
});

test("imports a published SKILL.md and rejects malformed frontmatter", async ({
  page,
}) => {
  await setup(page);
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("エンティティの種類").selectOption("skill");
  await dialog.getByLabel("SKILL.md", { exact: true }).setInputFiles({
    name: "SKILL.md",
    mimeType: "text/markdown",
    buffer: Buffer.from("---\nname: Invalid Name\n---\nInstructions"),
  });
  await expect(dialog.getByRole("alert")).toBeVisible();
  const skill =
    "---\nname: research\ndescription: Research primary sources\nlicense: MIT\n---\nCheck evidence before drawing conclusions.\n";
  await dialog.getByLabel("SKILL.md", { exact: true }).setInputFiles({
    name: "SKILL.md",
    mimeType: "text/markdown",
    buffer: Buffer.from(skill),
  });
  await expect(dialog.getByLabel("指示", { exact: true })).toHaveValue(skill);
  await expect(dialog.getByRole("alert")).toHaveCount(0);
});

test("imports a GitHub Skill directory with reference files", async ({
  page,
}) => {
  const errors = await setup(page);
  const skill =
    "---\nname: research\ndescription: Research primary sources\n---\nRead references/method.md when needed.\n";
  await page.route("**/api/skills/import", async (route) => {
    const request = route.request().postDataJSON();
    expect(request.url).toBe("https://github.com/example/skills");
    await route.fulfill({
      json: {
        skills: ["skills/research/SKILL.md", "skills/write/SKILL.md"],
        selected: request.skill_path
          ? {
              path: "skills/research/SKILL.md",
              source:
                "https://github.com/example/skills/blob/abc123/skills/research/SKILL.md",
              instructions: skill,
              files: [
                {
                  path: "references/method.md",
                  content: "Compare primary sources.",
                },
                {
                  path: "assets/chart.png",
                  content: "AAEC",
                  encoding: "base64",
                },
              ],
            }
          : null,
      },
    });
  });
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("エンティティの種類").selectOption("skill");
  await dialog
    .getByLabel("Skillの取得元URL")
    .fill("https://github.com/example/skills");
  await dialog.getByRole("button", { name: "URLからSkillを探す" }).click();
  await dialog
    .getByLabel("リポジトリ内のSkill")
    .selectOption("skills/research/SKILL.md");
  await dialog.getByRole("button", { name: "選択したSkillを取り込む" }).click();
  await expect(dialog.getByLabel("指示", { exact: true })).toHaveValue(skill);
  await dialog.getByText("取り込んだファイル (2)").click();
  await dialog.getByText("references/method.md", { exact: true }).click();
  await expect(dialog.getByText("Compare primary sources.")).toBeVisible();
  await dialog.getByText("assets/chart.png", { exact: true }).click();
  await expect(
    dialog.getByText("バイナリファイルはbase64で保存されます。"),
  ).toBeVisible();
  await dialog.getByLabel("名前").fill("Research");
  await dialog.getByLabel("説明").fill("Research primary sources");
  const submitted = page.waitForRequest(
    (request) =>
      new URL(request.url()).pathname === "/api/registry" &&
      request.method() === "POST",
  );
  await dialog
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  expect((await submitted).postDataJSON().config).toMatchObject({
    instructions: skill,
    files: [
      { path: "references/method.md", content: "Compare primary sources." },
      { path: "assets/chart.png", content: "AAEC", encoding: "base64" },
    ],
    source:
      "https://github.com/example/skills/blob/abc123/skills/research/SKILL.md",
  });
  expect(errors).toEqual([]);
});

test("clears an imported Skill while choosing from another repository", async ({
  page,
}) => {
  const errors = await setup(page);
  const skill =
    "---\nname: research\ndescription: Research sources\n---\nRead references/method.md.\n";
  await page.route("**/api/skills/import", async (route) => {
    const { url } = route.request().postDataJSON();
    await route.fulfill({
      json: url.endsWith("/first")
        ? {
            skills: ["SKILL.md"],
            selected: {
              path: "SKILL.md",
              source: `${url}/blob/abc123/SKILL.md`,
              instructions: skill,
              files: [
                { path: "references/method.md", content: "First repository." },
              ],
            },
          }
        : {
            skills: ["skills/one/SKILL.md", "skills/two/SKILL.md"],
            selected: null,
          },
    });
  });
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("エンティティの種類").selectOption("skill");
  await dialog
    .getByLabel("Skillの取得元URL")
    .fill("https://github.com/example/first");
  await dialog.getByRole("button", { name: "URLからSkillを探す" }).click();
  await expect(dialog.getByLabel("指示", { exact: true })).toHaveValue(skill);
  await dialog
    .getByLabel("Skillの取得元URL")
    .fill("https://github.com/example/second");
  await expect(dialog.getByLabel("指示", { exact: true })).toHaveValue("");
  await expect(dialog.getByText("取り込んだファイル (1)")).toHaveCount(0);
  await dialog.getByRole("button", { name: "URLからSkillを探す" }).click();
  await expect(dialog.getByLabel("リポジトリ内のSkill")).toBeVisible();
  await expect(dialog.getByLabel("指示", { exact: true })).toHaveValue("");
  expect(errors).toEqual([]);
});

test("imports a skills.sh registry page and its supporting files", async ({
  page,
}) => {
  const errors = await setup(page);
  const skill =
    "---\nname: editor\ndescription: Edit copy\n---\nRead references/style.md.\n";
  await page.route("**/api/skills/import", async (route) => {
    expect(route.request().postDataJSON().url).toBe(
      "https://skills.sh/example/skills/editor",
    );
    await route.fulfill({
      json: {
        skills: ["SKILL.md"],
        selected: {
          path: "SKILL.md",
          source: "https://skills.sh/example/skills/editor",
          instructions: skill,
          files: [
            { path: "references/style.md", content: "Use clear language." },
          ],
        },
      },
    });
  });
  await page.goto("/registry");
  await page
    .getByRole("button", { name: "エンティティを登録", exact: true })
    .click();
  const dialog = page.getByRole("dialog");
  await dialog.getByLabel("エンティティの種類").selectOption("skill");
  await dialog
    .getByLabel("Skillの取得元URL")
    .fill("https://skills.sh/example/skills/editor");
  await dialog.getByRole("button", { name: "URLからSkillを探す" }).click();
  await expect(dialog.getByLabel("指示", { exact: true })).toHaveValue(skill);
  await dialog.getByText("取り込んだファイル (1)").click();
  await dialog.getByText("references/style.md", { exact: true }).click();
  await expect(dialog.getByText("Use clear language.")).toBeVisible();
  expect(errors).toEqual([]);
});

for (const selected of [
  {
    source: "provider_credential:openrouter",
    id: "tenant-model",
    label: "Tenant のプロバイダ認証情報",
  },
  {
    source: "plan_connection:chatgpt",
    id: "plan-model",
    label: "個人 Plan 接続",
  },
  { source: "keyless:openai_compatible", id: "local-model", label: "Keyless" },
])
  test(`agent selection cascades ${selected.source} to its versioned Registry reference`, async ({
    page,
  }) => {
    await setup(
      page,
      [
        {
          id: "tenant-model",
          config: { provider: "openrouter", provider_credential: "openrouter" },
        },
        {
          id: "plan-model",
          config: { provider: "chatgpt", plan_connection: "chatgpt" },
        },
        {
          id: "local-model",
          config: {
            provider: "openai_compatible",
            endpoint: "http://localhost:11434/v1",
          },
        },
      ].map((entry) => ({
        ...entry,
        kind: "model",
        version: "2.1.0",
        name: { en: entry.id },
        description: { en: entry.id },
        capabilities: [],
        tags: [],
        languages: [],
        skills: [],
        schema: {},
      })),
    );
    await page.route("**/api/tenants/acme/plan-connections/chatgpt", (route) =>
      route.fulfill({ json: { enabled: true, connection: null } }),
    );
    await page.goto("/registry");
    await page
      .getByRole("button", { name: "エンティティを登録", exact: true })
      .click();
    const dialog = page.getByRole("dialog");
    await dialog.getByLabel("名前").fill("Source-first agent");
    await dialog
      .getByLabel("説明")
      .fill("Keeps a versioned Registry model reference");
    await dialog
      .locator('[name="instructions"]')
      .fill("Follow the task instructions carefully.");
    const provider = dialog.getByLabel("プロバイダー", { exact: true });
    const model = dialog.locator('[name="model"]');
    await expect(model).toBeDisabled();
    await provider.selectOption("plan_connection:chatgpt");
    await model.selectOption("plan-model@2.1.0");
    await expect(dialog.getByText("未接続", { exact: true })).toBeVisible();
    await expect(
      dialog.getByRole("link", { name: "ChatGPT Plan の個人設定" }),
    ).toHaveAttribute("href", "/settings?view=planConnections");
    await provider.selectOption(selected.source);
    if (selected.source !== "plan_connection:chatgpt")
      await expect(model).toHaveValue("");
    await expect(
      provider.locator(`option[value="${selected.source}"]`),
    ).toContainText(selected.label);
    await expect(model.locator('option:not([value=""])')).toHaveCount(1);
    await model.selectOption(`${selected.id}@2.1.0`);
    const sent = page.waitForRequest(
      (request) =>
        new URL(request.url()).pathname === "/api/registry" &&
        request.method() === "POST",
    );
    await dialog
      .getByRole("button", { name: "エンティティを登録", exact: true })
      .click();
    expect((await sent).postDataJSON().config.model).toEqual({
      id: selected.id,
      version: "2.1.0",
    });
  });

for (const [choice, expected] of [
  ["", undefined],
  ["off", "off"],
] as const) {
  test(`an Agent's prompt caching choice "${choice}" reaches registration`, async ({
    page,
  }) => {
    await setup(page);
    await page.goto("/registry");
    await page
      .getByRole("button", { name: "エンティティを登録", exact: true })
      .click();
    const dialog = page.getByRole("dialog");
    await dialog.getByLabel("エンティティの種類").selectOption("agent");
    await dialog.getByLabel("名前").fill("Cached agent");
    await dialog.getByLabel("説明").fill("Reads its prompt from the cache");
    await dialog.locator('[name="model"]').selectOption("model@1.0.0");
    await dialog.locator('[name="instructions"]').fill("Do the task.");
    await expect(
      dialog.getByText("プロバイダー側の自動キャッシュは止まりません"),
    ).toBeVisible();
    await dialog.getByLabel("プロンプトキャッシュ").selectOption(choice);
    const posted = page.waitForRequest(
      (request) =>
        new URL(request.url()).pathname === "/api/registry" &&
        request.method() === "POST",
    );
    await dialog
      .getByRole("button", { name: "エンティティを登録", exact: true })
      .click();
    // Omitted means on: the Run follows its model. "explicit" is never sent.
    expect((await posted).postDataJSON().config.prompt_cache).toBe(expected);
  });
}
