import type { PluginCheck, PluginComponent, PluginProblem } from "../api/types";
import { Disclosure, Dot } from "../components/patterns";
import { formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";

const text = localized<{
  manifest: string;
  mcp: string;
  skill: (name: string) => string;
  server: (name: string) => string;
  tool: (server: string, tool: string) => string;
  problems: Record<PluginProblem["problem"], string>;
  tested: (time: string) => string;
  passed: string;
  findings: (count: number) => string;
  outcomes: { ignored: string; skipped: string };
}>(
  {
    manifest: "Plugin manifest",
    mcp: "MCP server config",
    skill: (name) => `Skill: ${name}`,
    server: (name) => `MCP server: ${name}`,
    tool: (server, tool) => `${server} → ${tool}`,
    problems: {
      skipped: "was skipped despite being required",
      missing: "was not found in the package",
      unreachable: "failed to respond",
      untried: "connected, but no tool invocation verified it works",
      no_tool: "isn't exposed in a Run-compatible format",
      not_called: "was never invoked",
      call_failed: "returned an error when invoked",
    },
    tested: (time) => `Checked ${time}`,
    passed: "All required components passed isolated verification.",
    findings: (count) =>
      count === 1 ? "1 omitted component" : `${count} omitted components`,
    outcomes: { ignored: "Ignored", skipped: "Skipped" },
  },
  {
    manifest: "プラグインマニフェスト",
    mcp: "MCP サーバー設定",
    skill: (name) => `スキル: ${name}`,
    server: (name) => `MCP サーバー: ${name}`,
    tool: (server, tool) => `${server} / ${tool}`,
    problems: {
      skipped: "必須コンポーネントですがスキップされました",
      missing: "パッケージ内に存在しません",
      unreachable: "応答がありませんでした",
      untried: "接続できましたが、ツールの動作検証が実行されていません",
      no_tool: "Run から呼び出せる形式で公開されていません",
      not_called: "呼び出されませんでした",
      call_failed: "呼び出し時にエラーが発生しました",
    },
    tested: (time) => `テスト実行: ${time}`,
    passed: "指定された必須コンポーネントはすべて隔離テストに合格しました。",
    findings: (count) => `対象外となった項目（${count} 件）`,
    outcomes: { ignored: "無視", skipped: "スキップ" },
  },
);

export const useComponentName = () => {
  const copy = useCopy(text);
  return (component: PluginComponent): string => {
    if (component === "manifest") return copy.manifest;
    if (component === "mcp") return copy.mcp;
    return "skill" in component
      ? copy.skill(component.skill)
      : copy.server(component.server);
  };
};

const useProblem = () => {
  const copy = useCopy(text);
  const nameOf = useComponentName();
  return (problem: PluginProblem) => {
    const what =
      "component" in problem
        ? nameOf(problem.component)
        : "tool" in problem
          ? copy.tool(problem.server, problem.tool)
          : copy.server(problem.server);
    const cause =
      "cause" in problem
        ? problem.cause
        : "detail" in problem
          ? problem.detail
          : null;
    return { what, happened: copy.problems[problem.problem], cause };
  };
};

/** What one test showed about one copy: an observation, not a badge. */
export const CheckReport = ({ check }: { check: PluginCheck }) => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const nameOf = useComponentName();
  const describe = useProblem();
  return (
    <div className="grid min-w-0 gap-2.5 text-xs">
      {check.problems.length === 0 ? (
        <p>{copy.passed}</p>
      ) : (
        <ul className="grid gap-2">
          {check.problems.map((problem, index) => {
            const { what, happened, cause } = describe(problem);
            return (
              <li key={index} className="flex min-w-0 items-start gap-2">
                <Dot tone="danger" className="mt-1.5" />
                <span className="min-w-0 [overflow-wrap:anywhere]">
                  <span className="font-medium">{what}</span> — {happened}
                  {cause && (
                    <span className="block font-mono text-[11px] text-muted-foreground">
                      {cause}
                    </span>
                  )}
                </span>
              </li>
            );
          })}
        </ul>
      )}
      {check.findings.length > 0 && (
        <Disclosure summary={copy.findings(check.findings.length)}>
          <ul className="grid gap-1.5">
            {check.findings.map((finding, index) => (
              <li key={index} className="[overflow-wrap:anywhere]">
                <span className="text-faint">
                  {copy.outcomes[finding.outcome]}
                </span>{" "}
                {nameOf(finding.component)}
                <span className="block font-mono text-[11px] text-muted-foreground">
                  {finding.reason}: {finding.detail}
                </span>
              </li>
            ))}
          </ul>
        </Disclosure>
      )}
      <p className="font-mono text-[11px] text-faint [overflow-wrap:anywhere]">
        {copy.tested(formatDateTime(check.checked_at, locale))} · {check.digest}
      </p>
    </div>
  );
};
