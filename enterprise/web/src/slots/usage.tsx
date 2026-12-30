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
    title: "Plan",
    help: "A Run at work takes one Slot, in whichever Workspace of this Tenant. A Run that waits for a person, a service or more Budget takes none.",
    plan: "Plan",
    state: "State",
    active: "Active",
    troubles: {
      past_due: "Payment overdue",
      suspended: "Suspended",
      canceled: "Ended",
    },
    slots: "Slots",
    portal: "Manage plan and payment",
  },
  {
    title: "プラン",
    help: "作業中の Run は、このテナントのどのワークスペースでも、1 つにつきスロットを 1 つ使います。人、外部サービス、予算の追加を待つ Run は使いません。",
    plan: "プラン",
    state: "状態",
    active: "有効",
    troubles: {
      past_due: "支払い遅延",
      suspended: "一時停止",
      canceled: "終了",
    },
    slots: "スロット",
    portal: "プランと支払いを管理",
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
