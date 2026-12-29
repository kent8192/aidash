/**
 * What Aidash says about a completion, shown apart from the Agent's words. An
 * entry about files names itself in `pod`; the generated type of one has no
 * `report`, although the server sends `"files"` there.
 */
type Entry = { report?: string; pod?: string };

const headings = {
  "ja-JP": {
    could_not: "Agent がタスクを完了できないと宣言しました",
    ended_failed: "Aidash がタスクを失敗として終了しました",
    abandoned: "誰にも割り当てられなかったサブタスクを放棄しました",
    gitignore_unreadable:
      ".gitignore を評価できないため、Task Layer を残しました",
    fold_limit:
      "Fold が 2 GiB または 50,000 ファイルを超えたため、変更を反映していません",
    layer_discarded:
      "Task Layer が保存前に破棄されたため、変更を反映していません",
    layer_vanished:
      "Task Layer のボリュームが保存前に失われたため、変更を反映していません",
    layer_cleared: "Task Layer が先に消去されたため、変更を反映していません",
    checkpoint_unreadable:
      "保存したチェックポイントを読めないため、変更を反映していません",
    conflicts: "競合したパスを除いて、ファイルを反映しました",
    child_withheld: "子タスクがすべてのファイルを引き渡せませんでした",
    not_folded: "Fold の対象外のファイルは公開されていません",
    fold_conflicts: "子タスクのファイルを、競合したパスを除いて反映しました",
    files: "ファイルについての通知があります",
    more: "ほか",
  },
  "en-US": {
    could_not: "The Agent declared that it could not complete the Task",
    ended_failed: "Aidash ended the Task as failed",
    abandoned: "Subtasks nobody was given were abandoned",
    gitignore_unreadable:
      "The Task Layer was retained: .gitignore could not be evaluated",
    fold_limit: "Nothing was folded: the changes exceed 2 GiB or 50,000 files",
    layer_discarded:
      "The Task Layer was discarded before it was saved; its changes were not folded",
    layer_vanished:
      "The Task Layer's volume vanished before it was saved; its changes were not folded",
    layer_cleared:
      "The Task Layer was cleared first; its changes were not folded",
    checkpoint_unreadable:
      "The saved checkpoint cannot be read; the changes were not folded",
    conflicts: "Files were folded except for the conflicting paths",
    child_withheld: "A child Task did not hand over all its files",
    not_folded: "Files outside the Fold were not published",
    fold_conflicts:
      "A child Task's files were folded except for the conflicting paths",
    files: "There is a notice about files",
    more: "more:",
  },
};

export function CompletionReport({
  report,
  locale,
}: {
  report: ReadonlyArray<Entry>;
  locale: keyof typeof headings;
}) {
  const words: Record<string, string> = headings[locale];
  return (
    <ul className="grid gap-1 text-muted-foreground" data-completion-report>
      {report.map((entry, index) => {
        const data = entry as Record<string, unknown>;
        const list = [data.titles, data.conflicts, data.paths].find(
          Array.isArray,
        ) as string[] | undefined;
        const detail = [data.reason, data.error].find(
          (value) => typeof value === "string",
        ) as string | undefined;
        return (
          <li key={index} className="whitespace-pre-wrap break-words">
            {words[entry.pod ?? entry.report ?? "files"] ?? words.files}
            {detail ? `: ${detail}` : ""}
            {list?.length ? `: ${list.join(", ")}` : ""}
            {Number(data.more) > 0 ? ` (${words.more} ${data.more})` : ""}
          </li>
        );
      })}
    </ul>
  );
}
