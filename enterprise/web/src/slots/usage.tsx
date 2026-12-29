// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { FormFooter, Loaded, onSubmit } from "@/components/form";
import {
  Facts,
  Hint,
  Section,
  StateBadge,
  type Fact,
} from "@/components/patterns";
import { Input } from "@/components/ui/input";
import { formatDateTime } from "@/format";
import { Field, localized, useCopy, useI18n, type StatusTone } from "@/ui";
import { useWorkspace } from "@/workspaces/context";
import { billingQuery, saveSlotLimit, type WorkspaceBilling } from "../billing";

type Status = NonNullable<WorkspaceBilling["status"]>;

const text = localized<{
  title: string;
  help: string;
  inUse: string;
  of: (used: number, all: number) => string;
  unlimited: (used: number) => string;
  subscription: string;
  state: string;
  states: Record<Status, string>;
  included: string;
  until: string;
  limit: string;
  noLimit: string;
  field: string;
  hint: string;
  save: string;
  saved: string;
  ownerOnly: string;
}>(
  {
    title: "Slots",
    help: "A Run at work takes one Slot. A Run that waits for a person, a service or more Budget takes none.",
    inUse: "In use",
    of: (used, all) => `${used} of ${all}`,
    unlimited: (used) => `${used}, no limit`,
    subscription: "Subscription",
    state: "State",
    states: {
      active: "Active",
      past_due: "Payment overdue",
      suspended: "Suspended",
      canceled: "Ended",
    },
    included: "Slots included",
    until: "Grace period ends",
    limit: "Set by the Owner",
    noLimit: "No limit",
    field: "Slots to use at most",
    hint: "Leave it empty for no limit of your own. It cannot add Slots to the subscription.",
    save: "Save Slots",
    saved: "Saved",
    ownerOnly: "Only the Owner can limit the Slots.",
  },
  {
    title: "スロット",
    help: "作業中の Run は、1 つにつきスロットを 1 つ使います。人、外部サービス、予算の追加を待つ Run は使いません。",
    inUse: "使用中",
    of: (used, all) => `${used} / ${all}`,
    unlimited: (used) => `${used}（上限なし）`,
    subscription: "サブスクリプション",
    state: "状態",
    states: {
      active: "有効",
      past_due: "支払い遅延",
      suspended: "一時停止",
      canceled: "終了",
    },
    included: "含まれるスロット",
    until: "猶予期間の終わり",
    limit: "オーナーが決めた上限",
    noLimit: "上限なし",
    field: "使うスロットの上限",
    hint: "空のままにすると、独自の上限はなくなります。サブスクリプションのスロットは増やせません。",
    save: "スロットを保存",
    saved: "保存しました",
    ownerOnly: "スロットの上限を変更できるのはオーナーだけです。",
  },
);
const tones: Record<Status, StatusTone> = {
  active: "success",
  past_due: "warning",
  suspended: "danger",
  canceled: "danger",
};
/** The largest number the server takes. */
const SLOTS_MAX = 65_535;

/** The Slots and the subscription of the open Workspace. */
export function UsagePanel() {
  const copy = useCopy(text);
  const { workspace, owner } = useWorkspace();
  const billing = useQuery(billingQuery(workspace.id));
  return (
    <Section title={copy.title} description={copy.help}>
      <Loaded query={billing}>
        {(data) => (
          <>
            <Statement billing={data} />
            {owner ? (
              <SlotLimit key={data.slot_limit} initial={data.slot_limit} />
            ) : (
              <Hint>{copy.ownerOnly}</Hint>
            )}
          </>
        )}
      </Loaded>
    </Section>
  );
}

function Statement({ billing }: { billing: WorkspaceBilling }) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { active_slots, effective_slots, slot_limit } = billing;
  const facts: Fact[] = [
    [
      copy.inUse,
      effective_slots === null
        ? copy.unlimited(active_slots)
        : copy.of(active_slots, effective_slots),
      true,
    ],
    [copy.limit, slot_limit ?? copy.noLimit, true],
  ];
  if (billing.status !== null)
    facts.push(
      [copy.subscription, billing.tier],
      [
        copy.state,
        <StateBadge tone={tones[billing.status]}>
          {copy.states[billing.status]}
        </StateBadge>,
      ],
      [copy.included, billing.subscription_slots, true],
    );
  if (billing.status === "past_due")
    facts.push([
      copy.until,
      <time dateTime={billing.grace_ends_at}>
        {formatDateTime(billing.grace_ends_at, locale)}
      </time>,
    ]);
  return <Facts items={facts} />;
}

/** The Owner's own ceiling, below what the subscription includes. */
function SlotLimit({ initial }: { initial: number | null }) {
  const copy = useCopy(text);
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const save = useMutation({
    mutationFn: (limit: number | null) => saveSlotLimit(workspace.id, limit),
    onSuccess(saved) {
      client.setQueryData(billingQuery(workspace.id).queryKey, saved);
      toast.success(copy.saved);
    },
  });
  return (
    <form
      className="grid gap-3"
      onSubmit={onSubmit((form) => {
        const limit = String(form.get("slots"));
        save.mutate(limit ? Number(limit) : null);
      })}
    >
      <Field label={copy.field} hint={copy.hint}>
        <Input
          name="slots"
          type="number"
          inputMode="numeric"
          min={1}
          max={SLOTS_MAX}
          defaultValue={initial ?? ""}
        />
      </Field>
      <FormFooter
        label={copy.save}
        pending={save.isPending}
        error={save.error}
      />
    </form>
  );
}
