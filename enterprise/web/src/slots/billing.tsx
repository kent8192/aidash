// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { useQuery } from "@tanstack/react-query";
import { Notice } from "@/components/patterns";
import { OutsidePage } from "@/components/outside-page";
import { useTenant } from "@/tenants/context";
import { localized, useCopy } from "@/ui";
import { billingQuery, troubleOf } from "../billing";

const text = localized(
  {
    trouble: {
      past_due: "Payment for this Tenant is overdue.",
      suspended: "The subscription of this Tenant is suspended.",
      canceled: "The subscription of this Tenant has ended.",
    },
    effect: {
      past_due: "If it stays unpaid, no Run starts or resumes.",
      suspended: "Runs at work can go on, but no Run starts or resumes.",
      canceled: "Runs at work can go on, but no Run starts or resumes.",
    },
    update: "Update the payment method",
    ask: (owner: string) => `${owner} can update the payment method.`,
    askOwner: "An Owner of the Tenant can update the payment method.",
    together: (sentences: string[]) => sentences.join(" "),
  },
  {
    trouble: {
      past_due: "このテナントの支払いが遅れています。",
      suspended: "このテナントのサブスクリプションは一時停止中です。",
      canceled: "このテナントのサブスクリプションは終了しました。",
    },
    effect: {
      past_due: "未払いのままだと、Run の開始と再開ができなくなります。",
      suspended: "作業中の Run は続きますが、Run の開始と再開はできません。",
      canceled: "作業中の Run は続きますが、Run の開始と再開はできません。",
    },
    update: "支払い方法を更新",
    ask: (owner) => `支払い方法を更新できるのは ${owner} です。`,
    askOwner: "支払い方法を更新できるのは、テナントのオーナーです。",
    together: (sentences) => sentences.join(""),
  },
);

/**
 * Says on every screen that the open Tenant's payment is in trouble, with the
 * way out: the payment page for an Owner, the name of one for others.
 */
export function BillingNotice() {
  const copy = useCopy(text);
  const { tenant } = useTenant();
  const { data } = useQuery(billingQuery(tenant.id));
  const trouble = data && troubleOf(data);
  if (!trouble) return null;
  const { portal_url, owner_name } = data;
  const sentences = [copy.trouble[trouble], copy.effect[trouble]];
  if (!portal_url)
    sentences.push(owner_name ? copy.ask(owner_name) : copy.askOwner);
  return (
    <Notice
      role="status"
      tone="warning"
      className="shrink-0 rounded-none border-x-0 border-t-0 px-4 md:px-6"
    >
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2">
        <p>{copy.together(sentences)}</p>
        {portal_url && (
          <OutsidePage url={portal_url}>{copy.update}</OutsidePage>
        )}
      </div>
    </Notice>
  );
}
