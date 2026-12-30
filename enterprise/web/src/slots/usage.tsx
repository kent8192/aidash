// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { useQuery } from "@tanstack/react-query";
import { Loaded } from "@/components/form";
import { OutsidePage } from "@/components/outside-page";
import { Facts, Section, StateBadge, type Fact } from "@/components/patterns";
import { useTenant } from "@/tenants/context";
import { localized, useCopy, type StatusTone } from "@/ui";
import { billingQuery, troubleOf, type Trouble } from "../billing";

const text = localized(
  {
    title: "Subscription plan",
    help: "Each active Run uses one Slot across all Workspaces in this Tenant. Runs waiting on human input, external calls, or Budget do not consume a Slot.",
    plan: "Current plan",
    state: "Status",
    active: "Active",
    troubles: {
      past_due: "Past due",
      suspended: "Suspended",
      canceled: "Canceled",
    },
    slots: "Concurrent Slots",
    portal: "Manage billing & plan",
  },
  {
    title: "ご契約プラン",
    help: "稼働中の Run は、このテナント内の全ワークスペースを通じて 1 件につき 1 スロットを消費します。人の判断・外部処理・予算追加を待機中の Run はスロットを消費しません。",
    plan: "プラン名",
    state: "ステータス",
    active: "有効",
    troubles: {
      past_due: "支払い遅延",
      suspended: "停止中",
      canceled: "解約済み",
    },
    slots: "同時実行スロット数",
    portal: "プラン・お支払い管理",
  },
);
const tones: Record<Trouble, StatusTone> = {
  past_due: "warning",
  suspended: "danger",
  canceled: "danger",
};

/** The plan that the open Tenant pays for. */
export function UsagePanel() {
  const copy = useCopy(text);
  const { tenant } = useTenant();
  const billing = useQuery(billingQuery(tenant.id));
  return (
    <Section title={copy.title} description={copy.help}>
      <Loaded query={billing}>
        {(data) => {
          const trouble = troubleOf(data);
          const facts: Fact[] = [
            [copy.plan, data.plan],
            [
              copy.state,
              <StateBadge tone={trouble ? tones[trouble] : "success"}>
                {trouble ? copy.troubles[trouble] : copy.active}
              </StateBadge>,
            ],
            [copy.slots, data.slots, true],
          ];
          return (
            <>
              <Facts items={facts} />
              {data.portal_url && (
                <OutsidePage url={data.portal_url}>{copy.portal}</OutsidePage>
              )}
            </>
          );
        }}
      </Loaded>
    </Section>
  );
}
