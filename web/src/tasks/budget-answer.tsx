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
      task: (limit) => `The limit of this Task, ${limit} credits, is used up.`,
      workspace: (limit) =>
        `The monthly Budget of this Workspace, ${limit} credits, is used up.`,
      tenant: (limit) =>
        `The monthly Budget of the Tenant, ${limit} credits, is used up.`,
    },
    someBudget: "A Budget has no room for the next call.",
    parked:
      "Agents wait where they are and go on by themselves once there is room.",
    limits: {
      task: "New limit of this Task in credits",
      workspace: "New monthly Budget of the Workspace in credits",
      tenant: "New monthly Budget of the Tenant in credits",
    },
    empty: "Leave it empty for no limit here. The other Budgets still apply.",
    raise: "Raise limit",
    raised: "Raised. Waiting Agents go on.",
    ask: {
      task: (names) =>
        `The Requester of the Task or an administrator can raise it: ${names}`,
      workspace: (names) => `An administrator can raise it: ${names}`,
      tenant: (names) => `An administrator can raise it: ${names}`,
    },
  },
  {
    used: {
      task: (limit) =>
        `予算を使い切りました（このタスクの上限 ${limit} クレジット）。`,
      workspace: (limit) =>
        `予算を使い切りました（ワークスペースの上限 月 ${limit} クレジット）。`,
      tenant: (limit) =>
        `予算を使い切りました（テナントの上限 月 ${limit} クレジット）。`,
    },
    someBudget: "次の呼び出しに必要な予算が残っていません。",
    parked:
      "エージェントは作業の途中で待機しています。余裕ができると自動で再開します。",
    limits: {
      task: "このタスクの新しい上限（クレジット）",
      workspace: "ワークスペースの新しい月間予算（クレジット）",
      tenant: "テナントの新しい月間予算（クレジット）",
    },
    empty:
      "空のままにすると、ここでの上限はなくなります。ほかの予算は引き続き適用されます。",
    raise: "上限を引き上げる",
    raised: "引き上げました。待機中のエージェントが再開します。",
    ask: {
      task: (names) => `引き上げられるのは、依頼者と管理者です（${names}）。`,
      workspace: (names) => `引き上げられるのは管理者です（${names}）。`,
      tenant: (names) => `引き上げられるのは管理者です（${names}）。`,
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
