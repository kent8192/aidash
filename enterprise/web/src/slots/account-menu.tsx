// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { ChevronDown, ShieldCheck } from "lucide-react";
import { useId, useState } from "react";
import { OutsidePage } from "@/components/outside-page";
import { Hint } from "@/components/patterns";
import { useServers } from "@/desktop-servers";
import { menuItem } from "@/shell/styles";
import { localized, useCopy } from "@/ui";
import { markEnrollIntent } from "../gcip-intent";
import type { AccountEntriesProps } from "@/slots/types";

const text = localized(
  {
    setUp: "Configure 2-step verification",
    inBrowser: "2-step verification (manage in browser)",
    steps:
      'Sign in to Aidash in your browser, open Account settings, and select "Configure 2-step verification".',
    open: "Open Aidash in browser",
  },
  {
    setUp: "2 段階認証を設定",
    inBrowser: "2 段階認証（ブラウザで設定）",
    steps:
      "ブラウザ版 Aidash にサインインし、アカウント設定から「2 段階認証を設定」を選択してください。",
    open: "ブラウザで Aidash を開く",
  },
);

/**
 * Enrollment signs in again through the GCIP pool of this browser session,
 * which the server reads from the session. The desktop app signs in through
 * the system browser, so its people have to start from a page there.
 */
export const AccountEntries = ({ provider }: AccountEntriesProps) => {
  const servers = useServers();
  if (provider !== "gcip") return null;
  return (
    <div className="grid gap-px border-t border-border py-1.5">
      {servers ? (
        <InBrowser origin={servers.active?.origin ?? ""} />
      ) : (
        <SetUp />
      )}
    </div>
  );
};

const SetUp = () => {
  const copy = useCopy(text);
  return (
    <button
      type="button"
      className={menuItem}
      onClick={() => {
        markEnrollIntent();
        const query = new URLSearchParams({
          return_to: window.location.pathname + window.location.search,
        });
        window.location.assign(`/auth/login?${query}`);
      }}
    >
      <ShieldCheck aria-hidden />
      {copy.setUp}
    </button>
  );
};

const InBrowser = ({ origin }: { origin: string }) => {
  const copy = useCopy(text);
  const [open, setOpen] = useState(false);
  const id = useId();
  return (
    <>
      <button
        type="button"
        className={menuItem}
        aria-expanded={open}
        aria-controls={id}
        onClick={() => setOpen(!open)}
      >
        <ShieldCheck aria-hidden />
        <span className="flex-1">{copy.inBrowser}</span>
        <ChevronDown aria-hidden className={open ? "rotate-180" : undefined} />
      </button>
      {open && (
        <div id={id} className="grid gap-2 px-2 py-1.5">
          <Hint>{copy.steps}</Hint>
          <OutsidePage url={origin}>{copy.open}</OutsidePage>
        </div>
      )}
    </>
  );
};
