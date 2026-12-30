// Chromium 161's macOS headless shell can stall animation frames during clicks.
// The full Chromium installed by scripts/install-browser.sh runs headlessly too.
export const chromiumOptions =
  process.platform === "darwin" ? { channel: "chromium" } : {};
