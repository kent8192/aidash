/* global window, document, history, location, innerHeight, describe, before, it */
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { browser, $ } from "@wdio/globals";
import { Key } from "webdriverio";

/** The English words of the interface that this suite looks for. */
const labels = JSON.parse(
  readFileSync(new URL("../labels.json", import.meta.url), "utf8"),
);
const origins = JSON.parse(process.env.AIDASH_E2E_ORIGINS);
const phase = process.env.AIDASH_E2E_PHASE;
const status = async (index) =>
  (await fetch(`${origins[index]}/_test/status`)).json();

const textContains = async (value) => {
  await browser.waitUntil(
    async () => (await $("body").getText()).includes(value),
    {
      timeoutMsg: `Expected screen: ${value}`,
    },
  );
};
const button = async (text) => {
  const element = await $(`button=${text}`);
  await element.waitForClickable();
  await element.click();
};
const account = `button[aria-label="${labels.account}"]`;
const serverForm = `form[aria-label="${labels.addServer}"]`;
/** Servers are chosen in the account menu, and beside the sign-in before it. */
const openServers = async () => {
  if (await $(account).isExisting()) {
    await $(account).click();
    await button(labels.manageServers);
  } else {
    await $(`button[aria-label="${labels.switchServer}"]`).click();
  }
  await $(`[role="dialog"] ${serverForm}`).waitForExist();
};
const connect = async (name) => {
  await openServers();
  const server = await $(
    `[role="dialog"] button[aria-label="${labels.connectTo}${name}"]`,
  );
  await server.waitForClickable();
  await server.click();
};
const add = async (name, origin) => {
  await $(`${serverForm} input:not([type=url])`).setValue(name);
  const url = await $(`${serverForm} input[type=url]`);
  if (process.platform === "win32") {
    // WebView2's clear command can leave React's controlled value in place.
    // Keyboard editing delivers the same input events as replacing a saved URL.
    await url.click();
    await browser.keys([Key.Control, "a"]);
    await browser.keys(Key.Backspace);
    await url.addValue(origin);
  } else {
    await url.setValue(origin);
  }
  assert.equal(await url.getValue(), origin);
  await button(labels.saveServer);
};
const authorize = async () => {
  await button(labels.signIn);
  await $('nav a[href$="/tasks"]').waitForExist();
};
const follow = async (text) => {
  const link = await $(`a*=${text}`);
  await link.waitForClickable();
  await link.click();
};
const openSharedTask = async (workspace) => {
  await $(`button[aria-label^="${labels.changeWorkspace}"]`).click();
  await follow(workspace);
  await follow("Compare three papers");
  await $('[role="log"]').waitForExist();
};
const invoke = async (command, args = {}) => {
  return browser.executeAsync(
    (commandName, commandArgs, done) => {
      window.__TAURI_INTERNALS__.invoke(commandName, commandArgs).then(
        (value) => done({ value }),
        (error) => done({ rejected: String(error) }),
      );
    },
    command,
    args,
  );
};
const logout = async () => {
  await $(account).click();
  await button(labels.signOut);
  await textContains(labels.signInTitle);
};

describe(`Native desktop ${phase} (${process.platform})`, () => {
  before(async () => {
    await browser.tauri.switchWindow("main");
    await browser.execute(() => {
      localStorage.setItem("aidash-locale", "en-US");
      history.replaceState({}, "", "/");
    });
    await browser.refresh();
  });

  if (phase === "login") {
    it("opens bundled UI, rejects unsafe origins and signs in through the external fixture", async () => {
      await textContains(labels.connectTitle);
      assert.match(
        (
          await invoke("save_connection", {
            name: "Unsafe",
            origin: "http://example.com",
          })
        ).rejected,
        /HTTPS/,
      );
      await add("First", origins[0]);
      await authorize();
      await textContains(labels.tasks);
    });

    it("reads and answers a shared Task inside the window with the Bearer credential alone", async () => {
      await openSharedTask("First lab");
      const composer = await $("#main textarea");
      await composer.waitForClickable();
      await composer.setValue("Written in the desktop app");
      await button(labels.send);
      await browser.waitUntil(
        async () =>
          (await $('[role="log"]').getText()).includes(
            "Written in the desktop app",
          ),
        { timeoutMsg: "The message did not reach the conversation" },
      );
      // The Board is the same conversation without the small talk.
      const board = `[aria-label="${labels.filterView}"] button:last-child`;
      await $(board).click();
      await $(`${board}[aria-pressed="true"]`).waitForExist();
      await browser.waitUntil(
        async () => {
          const entries = await $('[role="log"]').getText();
          return [
            labels.claim,
            labels.announcement,
            labels.finding,
            labels.progress,
            labels.handover,
            labels.question,
            labels.candidate,
            labels.defect,
          ].every((kind) => entries.includes(kind));
        },
        { timeoutMsg: "The Board did not show every kind of entry" },
      );
      const geometry = await browser.execute(() => ({
        bottom: document.querySelector("#main").getBoundingClientRect().bottom,
        viewport: innerHeight,
      }));
      assert(
        geometry.bottom <= geometry.viewport + 1,
        JSON.stringify(geometry),
      );
      await browser.saveScreenshot(
        resolve("artifacts/wdio", process.platform, "board.png"),
      );
    });

    it("switches connection authority, leaves the first server alone and requires another HTTP login", async () => {
      await openServers();
      await add("Second", origins[1]);
      const left = (await status(0)).requests.length;
      await authorize();
      await openSharedTask("Second lab");
      const polls = async () =>
        (await status(1)).requests.filter(({ path }) => path === "/api/inbox")
          .length;
      const seen = await polls();
      await browser.waitUntil(async () => (await polls()) >= seen + 2);
      assert(!(await $("body").getText()).includes("First lab"));
      assert.equal((await status(0)).requests.length, left);
      await connect("First");
      await textContains(labels.signInTitle);
      await authorize();
      for (const index of [0, 1]) {
        const fixture = await status(index);
        assert.equal(fixture.logins, index === 0 ? 2 : 1);
        assert.equal(fixture.renewals, 0);
        assert.equal(fixture.revocations, 0);
        assert.equal(fixture.refreshRequests, 0);
        assert.equal(fixture.revokeRequests, 0);
        assert(fixture.requests.every((request) => !request.cookie));
        assert(fixture.requests.every((request) => !request.foreign));
      }
    });

    it("denies remote navigation and generic native IPC without exposing stored credentials", async () => {
      const before = await browser.getUrl();
      await browser.execute((origin) => {
        location.href = `${origin}/untrusted`;
      }, origins[1]);
      // Let the native navigation callback run before checking both URL and UI.
      await browser.pause(300);
      assert.equal(await browser.getUrl(), before);
      await $(account).waitForExist();
      // The page may name what waits, but not use the plugin behind it.
      for (const count of [2, 0])
        assert.deepEqual(
          await invoke("show_waiting", { count, notice: null }),
          {
            value: null,
          },
        );
      assert(
        (await invoke("plugin:notification|notify", { options: {} })).rejected,
      );
      assert(
        (await invoke("plugin:opener|open_url", { url: origins[1] })).rejected,
      );
      assert.equal(
        await browser.execute(() =>
          Object.values(localStorage).some((value) =>
            /aidash_(refresh|desktop)_/.test(value),
          ),
        ),
        false,
      );
    });
  } else if (phase === "restore") {
    it("does not restore or transmit HTTP refresh credentials in a new native process", async () => {
      await textContains(labels.signInTitle);
      const first = await status(0);
      assert.equal(first.logins, 2);
      assert.equal(first.renewals, 0);
      assert.equal(first.revocations, 0);
      assert.equal(first.refreshRequests, 0);
      assert.equal(first.revokeRequests, 0);
      await authorize();
      await connect("Second");
      await textContains(labels.signInTitle);
      await authorize();
      const second = await status(1);
      assert.equal(second.logins, 2);
      assert.equal(second.renewals, 0);
      assert.equal(second.revocations, 0);
      assert.equal(second.refreshRequests, 0);
      assert.equal(second.revokeRequests, 0);
      await logout();
      assert.equal((await status(1)).revocations, 0);
      assert.equal((await status(1)).revokeRequests, 0);
      await connect("First");
      await textContains(labels.signInTitle);
    });
  } else if (phase === "logged-out") {
    it("still requires interactive HTTP login after another native process restart", async () => {
      await textContains(labels.signInTitle);
      assert.deepEqual(await invoke("desktop_access"), { value: null });
      await connect("Second");
      await textContains(labels.signInTitle);
      assert.deepEqual(await invoke("desktop_access"), { value: null });
      for (const index of [0, 1]) {
        const fixture = await status(index);
        assert.equal(fixture.logins, index === 0 ? 3 : 2);
        assert.equal(fixture.renewals, 0);
        assert.equal(fixture.revocations, 0);
        assert.equal(fixture.refreshRequests, 0);
        assert.equal(fixture.revokeRequests, 0);
      }
    });
  } else {
    throw new Error(`Unknown acceptance phase: ${phase}`);
  }
});
