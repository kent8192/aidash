import { useEffect } from "react";
import { sessionFetch } from "./transport";

const REPORT_EVERY_MS = 15_000;

/**
 * Keeps the session of a person at work from idling out. The screens also ask
 * for news while nobody is there, so the server counts only these reports.
 */
export const useActivityReports = (signedIn: boolean): void => {
  useEffect(() => {
    if (!signedIn) return;
    let reported = 0;
    const report = () => {
      if (Date.now() - reported < REPORT_EVERY_MS) return;
      reported = Date.now();
      // The next read tells a lost session or server.
      sessionFetch("/auth/activity", { method: "POST" }).catch(() => undefined);
    };
    window.addEventListener("pointerdown", report);
    window.addEventListener("keydown", report);
    return () => {
      window.removeEventListener("pointerdown", report);
      window.removeEventListener("keydown", report);
    };
  }, [signedIn]);
};
