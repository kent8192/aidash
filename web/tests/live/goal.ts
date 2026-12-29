/** The Task of the golden path: web/scripts/start-goal.mjs starts it. */
export const goal = {
  title: "Rustフレームワークの競合調査",
  request: "Rust製Webフレームワークについて競合調査して",
};
/** Where people start; without a choice this is the Personal Workspace. */
export const home = process.env.AIDASH_E2E_WORKSPACE
  ? `/w/${process.env.AIDASH_E2E_WORKSPACE}/tasks`
  : "/";
