// Run inside the built worker without network or user credentials.
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { once } = require("node:events");
const { setTimeout: pause } = require("node:timers/promises");

const token = "t".repeat(43);
const port = 6080;
const browser = `http://127.0.0.1:${port}`;
const worker = spawn("/usr/bin/python3", ["/opt/aidash/account_handover.py"], {
  env: {
    ...process.env,
    AIDASH_ACP_HTTPS_PROXY: "http://192.0.2.20:3128",
  },
  stdio: ["pipe", "pipe", "inherit"],
});
const exit = once(worker, "exit");
let output = "";
worker.stdout.setEncoding("utf8").on("data", (chunk) => (output += chunk));
worker.stdin.end(
  JSON.stringify({
    job: {
      harness: "codex",
      timeout_seconds: 25,
      request: { operation: "authenticate" },
    },
    screen_token: token,
    screen_port: port,
  }),
);

async function waitForScreen() {
  for (let i = 0; i < 160; i++) {
    if (worker.exitCode !== null)
      throw Error("Authentication worker exited before the screen was ready");
    try {
      const response = await fetch(`${browser}/vnc.html`, {
        signal: AbortSignal.timeout(150),
      });
      if (response.ok) return;
    } catch {
      // The screen is still starting.
    }
    await pause(100);
  }
  throw Error("noVNC screen did not become ready");
}

async function firstFrame(screenToken) {
  const socket = new WebSocket(
    `ws://127.0.0.1:${port}/websockify?token=${screenToken}`,
    ["binary"],
  );
  socket.binaryType = "arraybuffer";
  try {
    return await new Promise((resolve, reject) => {
      const deadline = setTimeout(
        () => reject(Error("VNC handshake timed out")),
        3000,
      );
      socket.addEventListener("message", (event) => {
        clearTimeout(deadline);
        resolve(Buffer.from(event.data).toString("ascii"));
      });
      for (const event of ["close", "error"]) {
        socket.addEventListener(event, () => {
          clearTimeout(deadline);
          resolve(null);
        });
      }
    });
  } finally {
    if (socket.readyState === WebSocket.OPEN) socket.close();
  }
}

(async () => {
  await waitForScreen();
  assert.match(await firstFrame(token), /^RFB /);
  assert.equal(await firstFrame("x".repeat(43)), null);
  const [code] = await exit;
  assert.equal(code, 0);
  const reply = JSON.parse(output);
  assert.equal(reply.status, "failed");
  assert.equal(reply.prompt_queued, false);
  assert.deepEqual(reply.records, []);
  console.log("The fixed sign-in worker served a token-scoped noVNC screen.");
})().catch((error) => {
  console.error(error.message);
  worker.kill();
  process.exitCode = 1;
});
