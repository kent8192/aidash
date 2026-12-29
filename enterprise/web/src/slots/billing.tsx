// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { useQuery } from "@tanstack/react-query";
import { Notice } from "@/components/patterns";
import { formatDateTime } from "@/format";
import { localized, useCopy, useI18n } from "@/ui";
import { useWorkspace } from "@/workspaces/context";
import { billingQuery } from "../billing";

const text = localized(
  {
    grace: (until: string) =>
      `Payment for this Workspace is overdue. Its Slots stay available until ${until}.`,
    stopped: {
      past_due:
        "Payment for this Workspace is overdue and the grace period is over.",
      suspended: "This Workspace's subscription is suspended.",
      canceled: "This Workspace's subscription has ended.",
    },
    effect: "Runs at work can go on, but no Run starts or resumes.",
  },
  {
    grace: (until) =>
      `このワークスペースの支払いが遅れています。スロットを使えるのは ${until} までです。`,
    stopped: {
      past_due:
        "このワークスペースの支払いが遅れたまま、猶予期間が終わりました。",
      suspended: "このワークスペースのサブスクリプションは一時停止中です。",
      canceled: "このワークスペースのサブスクリプションは終了しました。",
    },
    effect: "作業中の Run は続きますが、Run の開始と再開はできません。",
  },
);

/** The banner that says when the open Workspace's subscription is in trouble. */
export function BillingNotice() {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const { data } = useQuery(billingQuery(workspace.id));
  if (!data || data.status === null || data.status === "active") return null;
  return (
    <Notice
      role="status"
      tone="warning"
      className="shrink-0 rounded-none border-x-0 border-t-0 px-4 md:px-6"
    >
      {data.status === "past_due" && data.effective_slots !== 0
        ? copy.grace(formatDateTime(data.grace_ends_at, locale))
        : `${copy.stopped[data.status]} ${copy.effect}`}
    </Notice>
  );
}
