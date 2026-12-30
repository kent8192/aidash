import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { api } from "../api/client";
import { queries, taskKey } from "../api/queries";
import { CreditsField } from "../components/credits-field";
import { FormFooter, Loaded, onSubmit } from "../components/form";
import { Hint, Loading, Sentences } from "../components/patterns";
import { formatCredits, parseCredits } from "../format";
import { Administrators } from "../tenants/administrators";
import { useTenant } from "../tenants/context";
import { tenantAllowance } from "../tenants/model";
import { localized, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { tightestCap, type Cap } from "./attention-model";
import { useTask } from "./context";
import { answerKey, mayDecide } from "./model";

const text = localized<{
  used: Record<Cap["scope"], (limit: string) => string>;
  someBudget: string;
  parked: string;
  limits: Record<Cap["scope"], string>;
  empty: string;
  raise: string;
  raised: string;
  ask: Record<Cap["scope"], (names: string) => string>;
}>(
  {
    used: {
      task: (limit) => `Task budget cap (${limit} credits) has been reached.`,
      workspace: (limit) =>
        `Workspace monthly budget (${limit} credits) has been reached.`,
      tenant: (limit) =>
        `Tenant monthly budget (${limit} credits) has been reached.`,
    },
    someBudget: "Remaining budget is insufficient for the next model call.",
    parked:
      "Runs are paused in place and will resume automatically once budget headroom is added.",
    limits: {
      task: "New Task budget cap (credits)",
      workspace: "New Workspace monthly budget (credits)",
      tenant: "New Tenant monthly budget (credits)",
    },
    empty: "Leave blank to remove this cap. Higher-level Budgets still apply.",
    raise: "Increase cap",
    raised: "Budget increased. Paused Runs will resume automatically.",
    ask: {
      task: (names) =>
        `Ask the Task Requester or an Administrator to raise this cap: ${names}`,
      workspace: (names) =>
        `Ask a Tenant Administrator to raise this cap: ${names}`,
      tenant: (names) =>
        `Ask a Tenant Administrator to raise this cap: ${names}`,
    },
  },
  {
    used: {
      task: (limit) => `タスク予算の上限（${limit} クレジット）に達しました。`,
      workspace: (limit) =>
        `ワークスペースの月間予算（${limit} クレジット）に達しました。`,
      tenant: (limit) =>
        `テナントの月間予算（${limit} クレジット）に達しました。`,
    },
    someBudget: "次のモデル呼び出しに必要な予算残高が不足しています。",
    parked:
      "エージェントは現在の状態で一時停止しており、上限を引き上げると自動で再開します。",
    limits: {
      task: "新しいタスク予算上限（クレジット）",
      workspace: "新しいワークスペース月間予算（クレジット）",
      tenant: "新しいテナント月間予算（クレジット）",
    },
    empty:
      "空欄にするとこの上限を解除します。上位の予算制限は引き続き適用されます。",
    raise: "上限を引き上げる",
    raised: "予算上限を更新しました。待機中のエージェントが再開します。",
    ask: {
      task: (names) => `上限の変更は依頼者または管理者（${names}）が行えます。`,
      workspace: (names) => `上限の変更は管理者（${names}）が行えます。`,
      tenant: (names) => `上限の変更は管理者（${names}）が行えます。`,
    },
  },
);

/** Which limit stopped the Task, and more room under it. */
export function BudgetAnswer({ finish }: { finish: (done?: string) => void }) {
  const copy = useCopy(text);
  const { tenant } = useTenant();
  const { workspace } = useWorkspace();
  const { task } = useTask();
  const usage = useQuery(queries.usage(workspace.id));
  const month = useQuery(queries.tenant(tenant.id));
  // Without the Tenant's own numbers the others still tell something.
  if (month.isPending) return <Loading />;
  return (
    <Loaded query={usage}>
      {({ workspace: allowance, tasks }) => {
        const cap = tightestCap({
          task: tasks.find(({ task_id }) => task_id === task.id),
          workspace: allowance,
          tenant: month.data && tenantAllowance(month.data.usage_summary),
        });
        return cap ? (
          <UsedUp key={cap.scope} cap={cap} finish={finish} />
        ) : (
          <p className="text-[13px]">
            <Sentences of={[copy.someBudget, copy.parked]} />
          </p>
        );
      }}
    </Loaded>
  );
}

function UsedUp({
  cap: { scope, limit },
  finish,
}: {
  cap: Cap;
  finish: (done?: string) => void;
}) {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const client = useQueryClient();
  const { tenant, administers: runsTenant } = useTenant();
  const { workspace, identity } = useWorkspace();
  const { task } = useTask();
  const raise = useMutation({
    mutationKey: answerKey(task.id),
    mutationFn: (credits: number | null): Promise<unknown> => {
      switch (scope) {
        case "task":
          return api.tasks.update(workspace.id, task.id, {
            budget_limit_nanocredits: credits,
          });
        case "workspace":
          return api.workspaces.update(workspace.id, {
            monthly_budget_nanocredits: credits,
          });
        case "tenant":
          return api.tenants.update(tenant.id, {
            monthly_budget_nanocredits: credits,
          });
      }
    },
    onSettled: () => {
      for (const { queryKey } of [
        queries.usage(workspace.id),
        queries.tenant(tenant.id),
        queries.tenants(),
        queries.workspaces(),
        queries.inbox(),
        { queryKey: taskKey(workspace.id, task.id) },
      ])
        void client.invalidateQueries({ queryKey });
    },
  });
  const may =
    scope === "task" ? mayDecide(task, workspace, identity) : runsTenant;
  return (
    <>
      <p className="text-[13px]">
        <Sentences
          of={[copy.used[scope](formatCredits(limit, locale)), copy.parked]}
        />
      </p>
      {may ? (
        <form
          className="grid min-w-0 gap-3"
          onSubmit={onSubmit((form) =>
            raise.mutate(parseCredits(String(form.get("limit"))), {
              onSuccess: () => finish(copy.raised),
            }),
          )}
        >
          <CreditsField
            name="limit"
            label={copy.limits[scope]}
            hint={copy.empty}
            // Room for as much again is what most Tasks need to finish.
            initial={limit * 2}
          />
          <FormFooter
            label={copy.raise}
            pending={raise.isPending}
            error={raise.error}
          />
        </form>
      ) : (
        <Administrators>
          {(names) => <Hint>{copy.ask[scope](names)}</Hint>}
        </Administrators>
      )}
    </>
  );
}
