import type { JudgmentActivity } from "./generated/models";
import { useI18n } from "./ui";

export function JudgmentDetails({
  activity,
}: {
  activity?: JudgmentActivity | null;
}) {
  const { locale } = useI18n();
  if (!activity) return null;
  const ja = locale === "ja-JP";
  return (
    <details className="w-full break-words text-xs">
      <summary>
        {ja ? "ゴール判定" : "Goal judgment"} · {activity.dispatches}{" "}
        {ja ? "回" : "dispatches"} · {activity.active_ms / 1000} s
        {activity.incomplete &&
          (ja ? " · 検証未完了" : " · Verification incomplete")}
      </summary>
      <p>
        {ja
          ? "各試行の費用（ナノクレジット）"
          : "Cost per attempt (nanocredits)"}{" "}
        {activity.costs.map((cost) => cost ?? "—").join(" / ")}
      </p>
      {activity.judgment && !activity.incomplete && (
        <p>
          <strong>{activity.judgment.verdict}</strong> ·{" "}
          {activity.judgment.reason}
        </p>
      )}
      <ol className="font-mono">
        {activity.tools.map((tool, index) => (
          <li key={index}>
            {tool.turn + 1} · {tool.operation} {tool.source_run} {tool.target}{" "}
            {tool.denied && (ja ? "拒否" : "Denied")}
          </li>
        ))}
      </ol>
    </details>
  );
}
