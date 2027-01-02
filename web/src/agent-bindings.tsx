import { Check, Hint } from "./components/patterns";
import { localized, useCopy } from "./ui";

/** The removable tools of `DEFAULT_TOOLS` in aidash-domain, in its order.
 * `scripts/static_checks.py registry-policies` compares the two. */
export const defaults = [
  "message_search",
  "task_wait",
  "work_claim",
  "work_claim_renew",
  "work_claim_release",
  "help_request",
  "agent_discover",
  "specialist_create",
  "artifact_publish",
  "goal_propose",
  "connection_request",
  "memory_lookup",
  "plugin_check",
  "duty_create",
  "duty_list",
  "duty_update",
  "file_search",
  "file_import",
  "file_read",
  "skill_asset_read",
] as const;
type DefaultTool = (typeof defaults)[number];

const text = localized<{
  legend: string;
  help: string;
  tools: Record<DefaultTool, string>;
}>(
  {
    legend: "Built-in tools",
    help: "Enabled by default unless unchecked.",
    tools: {
      message_search: "Search Task messages",
      task_wait: "Wait for a Duty event",
      work_claim: "Acquire a Work Claim",
      work_claim_renew: "Renew a Work Claim with progress",
      work_claim_release: "Release a Work Claim",
      help_request: "Request another Participant",
      agent_discover: "List available peer Agents",
      specialist_create: "Spawn a Task-local Agent",
      artifact_publish: "Publish an Artifact",
      goal_propose: "Propose a Goal revision",
      connection_request: "Request a Connection from admins",
      memory_lookup: "Query Workspace Memory",
      plugin_check: "Run an isolated Plugin test",
      duty_create: "Draft a new Duty",
      duty_list: "List Workspace Duties",
      duty_update: "Update a Duty definition",
      file_search: "Search Workspace files & Artifacts",
      file_import: "Import a file into Scratch Space",
      file_read: "Read file contents",
      skill_asset_read: "Read Skill reference assets",
    },
  },
  {
    legend: "標準ツール",
    help: "チェックを外したツール以外はすべてエージェントに付与されます。",
    tools: {
      message_search: "タスク内のメッセージを検索",
      task_wait: "定期タスクのイベント到着を待機",
      work_claim: "作業ロック（Work Claim）を取得",
      work_claim_renew: "進捗を示して作業ロックを延長",
      work_claim_release: "作業ロックを解放",
      help_request: "追加の参加者をリクエスト",
      agent_discover: "利用可能なエージェントを検索",
      specialist_create: "タスク専用エージェントを作成",
      artifact_publish: "成果物をタスクへ公開",
      goal_propose: "ゴール改訂を提案",
      connection_request: "管理者へ接続の追加を依頼",
      memory_lookup: "ワークスペースメモリを検索",
      plugin_check: "プラグインの隔離テストを実行",
      duty_create: "定期タスクの下書きを作成",
      duty_list: "定期タスク一覧を取得",
      duty_update: "定期タスク定義を更新",
      file_search: "ファイル・成果物を検索",
      file_import: "ファイルを作業領域へ取り込み",
      file_read: "ファイル内容を読み取り",
      skill_asset_read: "スキルの付属アセットを読み取り",
    },
  },
);

const field = "default_tools";
/** The default tools whose box the person cleared in the submitted form. */
export const removedDefaults = (form: FormData): string[] => {
  const kept = form.getAll(field);
  return defaults.filter((tool) => !kept.includes(tool));
};
/** One box for each default tool, checked unless the Agent goes without it. */
export const DefaultTools = ({ removed = [] }: { removed?: string[] }) => {
  const copy = useCopy(text);
  return (
    <fieldset className="grid min-w-0 gap-3">
      <legend className="sr-only">{copy.legend}</legend>
      <Hint>{copy.help}</Hint>
      <div className="grid gap-x-4 gap-y-2 sm:grid-cols-2">
        {defaults.map((tool) => (
          <Check
            key={tool}
            name={field}
            value={tool}
            defaultChecked={!removed.includes(tool)}
          >
            {copy.tools[tool]}{" "}
            <code className="text-[11px] text-faint">{tool}</code>
          </Check>
        ))}
      </div>
    </fieldset>
  );
};
