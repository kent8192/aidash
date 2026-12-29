/* global window, document, history, location, innerHeight, MouseEvent, describe, before, it */
import assert from "node:assert/strict";
import { resolve } from "node:path";
import { browser, $ } from "@wdio/globals";
import { Key } from "webdriverio";

const origins = JSON.parse(process.env.AIDASH_E2E_ORIGINS);
const phase = process.env.AIDASH_E2E_PHASE;
const status = async (index) =>
  (await fetch(`${origins[index]}/_test/status`)).json();

async function textContains(value) {
  await browser.waitUntil(
    async () => (await $("body").getText()).includes(value),
    {
      timeoutMsg: `Expected screen: ${value}`,
    },
  );
}
async function button(text) {
  const element = await $(`button=${text}`);
  await element.waitForClickable();
  await element.click();
}
// The connection bar and form carry accessible names rather than CSS hooks.
const connections = '[aria-label="Aidash connections"]';
async function select(name) {
  // Native <option> clicks differ across embedded WebDriver implementations.
  // Dispatch the select's change event to exercise the real React/native path.
  await browser.execute(
    (bar, label) => {
      const select = document.querySelector(
        `${bar} select[aria-label="Connection"]`,
      );
      const option = [...select.options].find(
        (item) => item.textContent === label,
      );
      if (!option) throw new Error(`Missing connection: ${label}`);
      select.value = option.value;
      select.dispatchEvent(new Event("change", { bubbles: true }));
    },
    connections,
    name,
  );
}
async function add(name, origin) {
  await select("Manage connections");
  await textContains("Connect to Aidash");
  await $("main form input:not([type=url])").setValue(name);
  const url = await $("main form input[type=url]");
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
  await button("Save and connect");
}
const signIn = "Sign in to Aidash";
async function authorize() {
  await button("Sign in");
  // The navigation rail names its destinations through aria-label only.
  await $('a[aria-label="Tasks"]').waitForExist();
}
async function follow(text) {
  const link = await $(`a*=${text}`);
  await link.waitForClickable();
  await link.click();
}
async function openSharedTask(workspace) {
  await $('button[aria-label^="Switch Workspace"]').click();
  await follow(workspace);
  await follow("Compare three papers");
  await $('[role="tab"]').waitForExist();
}
async function invoke(command, args = {}) {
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
}
async function logout() {
  await $('button[aria-label="Account settings"]').click();
  await button("Log out on this device");
  await textContains(signIn);
}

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
      await textContains("Connect to Aidash");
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
      await textContains("Tasks");
    });

    it("reads and answers a shared Task inside the window with the Bearer credential alone", async () => {
      await openSharedTask("First lab");
      const composer = await $("#main textarea");
      await composer.waitForClickable();
      await composer.setValue("Written in the desktop app");
      await button("Send");
      await browser.waitUntil(
        async () =>
          (await $('[role="log"]').getText()).includes(
            "Written in the desktop app",
          ),
        { timeoutMsg: "The message did not reach the conversation" },
      );
      // A tab opens on pointer down; embedded drivers only dispatch the click.
      await browser.execute(() =>
        [...document.querySelectorAll('[role="tab"]')]
          .find((tab) => tab.textContent === "Board")
          .dispatchEvent(new MouseEvent("mousedown", { bubbles: true })),
      );
      await browser.waitUntil(
        async () => {
          const headings = await browser.execute(() =>
            [
              ...document.querySelectorAll(
                '[role="tabpanel"][data-state="active"] h2',
              ),
            ].map((heading) => heading.textContent),
          );
          return [
            "Exclusive work",
            "Announcement",
            "Finding",
            "Progress",
            "Handover",
            "Question",
            "Candidate submitted",
            "Defect found by the Goal judge",
          ].every((lane) =>
            headings.some((heading) => heading.startsWith(lane)),
          );
        },
        { timeoutMsg: "The Board did not show its lanes" },
      );
      const geometry = await browser.execute(
        (bar) => ({
          bottom: document
            .querySelector(bar)
            .parentElement.getBoundingClientRect().bottom,
          viewport: innerHeight,
        }),
        connections,
      );
      assert(
        geometry.bottom <= geometry.viewport + 1,
        JSON.stringify(geometry),
      );
      await browser.saveScreenshot(
        resolve("artifacts/wdio", process.platform, "board.png"),
      );
    });

    it("switches connection authority, leaves the first server alone and requires another HTTP login", async () => {
      await add("Second", origins[1]);
      const left = (await status(0)).requests.length;
      await authorize();
      await openSharedTask("Second lab");
      const polls = async () =>
        (await status(1)).requests.filter(({ path }) =>
          path.endsWith("/messages"),
        ).length;
      const seen = await polls();
      await browser.waitUntil(async () => (await polls()) >= seen + 2);
      assert(!(await $("body").getText()).includes("First lab"));
      assert.equal((await status(0)).requests.length, left);
      await select(`First · ${origins[0]}`);
      await textContains(signIn);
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
      await $(connections).waitForExist();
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
      await textContains(signIn);
      const first = await status(0);
      assert.equal(first.logins, 2);
      assert.equal(first.renewals, 0);
      assert.equal(first.revocations, 0);
      assert.equal(first.refreshRequests, 0);
      assert.equal(first.revokeRequests, 0);
      await authorize();
      await select(`Second · ${origins[1]}`);
      await textContains(signIn);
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
      await select(`First · ${origins[0]}`);
      await textContains(signIn);
    });
  } else if (phase === "logged-out") {
    it("still requires interactive HTTP login after another native process restart", async () => {
      await textContains(signIn);
      assert.deepEqual(await invoke("desktop_access"), { value: null });
      await select(`Second · ${origins[1]}`);
      await textContains(signIn);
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
