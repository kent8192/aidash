import { Check, Hint } from "./components/patterns";
import { localized, useCopy } from "./ui";

/** The removable tools of `DEFAULT_TOOLS` in aidash-domain, in its order.
 * `scripts/static_checks.py registry-policies` compares the two. */
export const defaults = [
  "connection_request",
  "thread_observe",
  "thread_search",
  "task_wait",
  "file_search",
  "drive_search",
  "drive_copy",
  "file_read",
  "task_create",
  "task_delegate",
  "agent_discover",
  "deliverable_note",
  "thread_message",
  "attachment_copy",
  "duty_create",
  "duty_list",
  "duty_update",
  "duty_delete",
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
      connection_request: "Ask the Owner for a Connection",
      thread_observe: "Read the Task's conversation",
      thread_search: "Search the Task's conversation",
      task_wait: "Wait for something to happen",
      file_search: "Search Workspace files",
      drive_search: "Search connected drives",
      drive_copy: "Copy a file from a connected drive",
      file_read: "Read a file",
      task_create: "Start another Task",
      task_delegate: "Bring in another Agent",
      agent_discover: "Look up the Workspace's Agents",
      deliverable_note: "Add notes to a result",
      thread_message: "Post to the conversation",
      attachment_copy: "Copy an attachment to its Scratch Space",
      duty_create: "Draft a Duty",
      duty_list: "Look up Duties",
      duty_update: "Change a Duty",
      duty_delete: "Delete a Duty",
      skill_asset_read: "Read the files of a Skill",
    },
  },
  {
    legend: "既定のツール",
    help: "チェックを外したもの以外は、すべてエージェントが使えます。",
    tools: {
      connection_request: "オーナーに接続を依頼する",
      thread_observe: "タスクの会話を読む",
      thread_search: "タスクの会話を検索する",
      task_wait: "出来事を待つ",
      file_search: "ワークスペースのファイルを検索する",
      drive_search: "接続したドライブを検索する",
      drive_copy: "接続したドライブからファイルをコピーする",
      file_read: "ファイルを読む",
      task_create: "別のタスクを始める",
      task_delegate: "別のエージェントに加わってもらう",
      agent_discover: "ワークスペースのエージェントを調べる",
      deliverable_note: "結果に注記を付ける",
      thread_message: "会話に投稿する",
      attachment_copy: "添付ファイルを作業領域にコピーする",
      duty_create: "職務の下書きを作る",
      duty_list: "職務を調べる",
      duty_update: "職務を変更する",
      duty_delete: "職務を削除する",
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
/** One box for each default tool, all checked at first. */
export function DefaultTools() {
  const copy = useCopy(text);
  return (
    <fieldset className="grid min-w-0 gap-3">
      <legend className="sr-only">{copy.legend}</legend>
      <Hint>{copy.help}</Hint>
      <div className="grid gap-x-4 gap-y-2 sm:grid-cols-2">
        {defaults.map((tool) => (
          <Check key={tool} name={field} value={tool} defaultChecked>
            {copy.tools[tool]}{" "}
            <code className="text-[11px] text-faint">{tool}</code>
          </Check>
        ))}
      </div>
    </fieldset>
  );
}
