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
      past_due: "Tenant payment is past due.",
      suspended: "Tenant subscription is suspended.",
      canceled: "Tenant subscription has been canceled.",
    },
    effect: {
      past_due: "New Runs cannot start or resume until payment is settled.",
      suspended: "Active Runs may finish, but no new Runs can start or resume.",
      canceled: "Active Runs may finish, but no new Runs can start or resume.",
    },
    update: "Update billing method",
    ask: (owner: string) => `Contact ${owner} to update the billing method.`,
    askOwner: "Contact a Tenant Owner to update the billing method.",
    together: (sentences: string[]) => sentences.join(" "),
  },
  {
    trouble: {
      past_due: "このテナントのお支払いが延滞しています。",
      suspended: "このテナントのサブスクリプションは停止中です。",
      canceled: "このテナントのサブスクリプションは解約済みです。",
    },
    effect: {
      past_due: "お支払いが完了するまで、新規 Run の開始・再開が停止します。",
      suspended:
        "実行中の Run は継続できますが、新規の開始・再開はできません。",
      canceled: "実行中の Run は継続できますが、新規の開始・再開はできません。",
    },
    update: "お支払い方法を更新",
    ask: (owner) => `お支払い方法の更新は ${owner} へご依頼ください。`,
    askOwner: "お支払い方法の更新はテナントオーナーへご依頼ください。",
    together: (sentences) => sentences.join(""),
  },
);

/**
 * Says on every screen that the open Tenant's payment is in trouble, with the
 * way out: the payment page for an Owner, the name of one for others.
 */
export const BillingNotice = () => {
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
};
