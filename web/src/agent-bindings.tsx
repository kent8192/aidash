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
    legend: "Default tools",
    help: "An Agent has all of these unless you clear one.",
    tools: {
      message_search: "Search the Task's conversation",
      task_wait: "Wait for the event of a Duty",
      work_claim: "Claim exclusive work",
      work_claim_renew: "Keep exclusive work by showing progress",
      work_claim_release: "Give up exclusive work",
      help_request: "Ask another Agent to join the Task",
      agent_discover: "Look up the Agents it can work with",
      specialist_create: "Create a Specialist for this Task",
      artifact_publish: "Publish an Artifact to the Task",
      goal_propose: "Propose a revision of the Goal",
      connection_request: "Ask an administrator for a Connection",
      memory_lookup: "Look up notes in Memory",
      plugin_check: "Test a Plugin in isolation",
      duty_create: "Draft a Duty",
      duty_list: "Look up Duties",
      duty_update: "Change a Duty",
      file_search: "Search files and Artifacts",
      file_import: "Copy a file to its Scratch Space",
      file_read: "Read a file",
      skill_asset_read: "Read the files of a Skill",
    },
  },
  {
    legend: "既定のツール",
    help: "チェックを外したもの以外は、すべてエージェントが使えます。",
    tools: {
      message_search: "タスクの会話を検索する",
      task_wait: "職務のイベントを待つ",
      work_claim: "作業の担当を宣言する",
      work_claim_renew: "進捗を示して担当を続ける",
      work_claim_release: "担当を手放す",
      help_request: "別のエージェントに参加を頼む",
      agent_discover: "協力できるエージェントを調べる",
      specialist_create: "このタスク専用の専門エージェントを作る",
      artifact_publish: "アーティファクトをタスクに公開する",
      goal_propose: "ゴールの改訂を提案する",
      connection_request: "管理者に接続を依頼する",
      memory_lookup: "メモリーのノートを調べる",
      plugin_check: "プラグインを隔離して検査する",
      duty_create: "職務の下書きを作る",
      duty_list: "職務を調べる",
      duty_update: "職務を変更する",
      file_search: "ファイルとアーティファクトを検索する",
      file_import: "ファイルを作業領域にコピーする",
      file_read: "ファイルを読む",
      skill_asset_read: "スキルに付属するファイルを読む",
    },
  },
);

const field = "default_tools";
/** The default tools whose box the person cleared in the submitted form. */
export function removedDefaults(form: FormData): string[] {
  const kept = form.getAll(field);
  return defaults.filter((tool) => !kept.includes(tool));
}
/** One box for each default tool, checked unless the Agent goes without it. */
export function DefaultTools({ removed = [] }: { removed?: string[] }) {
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
}
