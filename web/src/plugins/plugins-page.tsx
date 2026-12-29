import { useQuery } from "@tanstack/react-query";
import { useNavigate, useSearch } from "@tanstack/react-router";
import { Plus, Puzzle } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import type { Plugin, PluginSource } from "../api/types";
import { Loaded } from "../components/form";
import {
  Disclosure,
  EmptyState,
  Facts,
  Hint,
  MainColumn,
  RowList,
  ScreenHeader,
  StateBadge,
  type Fact,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { usePeople } from "../people";
import { localized, useCopy, type StatusTone } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { AddPluginDialog } from "./add-dialog";
import { PluginDataDialog } from "./data-dialog";
import { EnableDialog } from "./enable-dialog";
import { verdictOf, type TestVerdict } from "./model";
import { CheckReport } from "./report";
import { TestDialog } from "./test-dialog";

const text = localized<{
  title: string;
  about: string;
  add: string;
  empty: string;
  emptyBody: string;
  enabled: string;
  notEnabled: string;
  verdicts: Record<TestVerdict, string>;
  source: string;
  marketplace: (id: string, version: string) => string;
  artifact: (id: string, version: number) => string;
  skills: string;
  servers: string;
  license: string;
  savedBy: string;
  data: string;
  keepsData: string;
  noData: string;
  test: string;
  enable: string;
  manageData: string;
  report: string;
  label: (action: string, name: string) => string;
}>(
  {
    title: "Plugins",
    about:
      "A Plugin bundles Skills and MCP servers as one pinned copy. Tests show what worked in isolation; only a person's decision lets Agents use it.",
    add: "Bring in a Plugin",
    empty: "No Plugins yet",
    emptyBody:
      "Bring one in from GitHub, from the Marketplace, or from a folder that a Task published.",
    enabled: "Enabled",
    notEnabled: "Not enabled",
    verdicts: {
      untested: "Not tested",
      passed: "Test passed",
      failed: "Test did not pass",
    },
    source: "Source",
    marketplace: (id, version) => `Marketplace ${id}, version ${version}`,
    artifact: (id, version) => `Artifact ${id}, version ${version}`,
    skills: "Skills",
    servers: "Servers",
    license: "License",
    savedBy: "Saved by",
    data: "Data",
    keepsData: "Kept between Runs",
    noData: "Private to each Run",
    test: "Test",
    enable: "Save and enable",
    manageData: "Manage data",
    report: "Last test",
    label: (action, name) => `${action}: ${name}`,
  },
  {
    title: "プラグイン",
    about:
      "プラグインは、スキルと MCP サーバーを 1 つの固定版にまとめたものです。検査で分かるのは、隔離した環境で何が動いたかだけです。エージェントが使えるようにするのは、人の判断です。",
    add: "プラグインを取り込む",
    empty: "プラグインはまだありません",
    emptyBody:
      "GitHub、マーケットプレイス、またはタスクが公開したフォルダーから取り込めます。",
    enabled: "有効",
    notEnabled: "未有効化",
    verdicts: {
      untested: "未検査",
      passed: "検査に合格",
      failed: "検査に不合格",
    },
    source: "取り込み元",
    marketplace: (id, version) => `マーケットプレイス ${id}（${version}）`,
    artifact: (id, version) => `アーティファクト ${id}（第 ${version} 版）`,
    skills: "スキル",
    servers: "サーバー",
    license: "ライセンス",
    savedBy: "保存した人",
    data: "データ",
    keepsData: "Run が終わっても残す",
    noData: "Run ごとに独立",
    test: "検査する",
    enable: "保存して有効にする",
    manageData: "データを管理",
    report: "最後の検査",
    label: (action, name) => `${action}: ${name}`,
  },
);

const verdictTone: Record<TestVerdict, StatusTone> = {
  untested: "neutral",
  passed: "success",
  failed: "danger",
};
type Open = { dialog: "test" | "enable" | "data"; id: string };

export function PluginsPage() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const from = useSearch({ from: "/signed-in/w/$ws/plugins" });
  const navigate = useNavigate({ from: "/w/$ws/plugins" });
  const plugins = useQuery(queries.plugins(workspace.id));
  const [adding, setAdding] = useState(false);
  const [open, setOpen] = useState<Open>();
  const shown = plugins.data?.find((plugin) => plugin.id === open?.id);
  const close = () => setOpen(undefined);
  const closeAdd = () => {
    setAdding(false);
    void navigate({ search: {}, replace: true });
  };
  const add = (
    <Button type="button" size="sm" onClick={() => setAdding(true)}>
      <Plus aria-hidden />
      {copy.add}
    </Button>
  );
  return (
    <>
      <ScreenHeader title={copy.title} actions={add} />
      <MainColumn wide>
        <Hint>{copy.about}</Hint>
        <Loaded query={plugins}>
          {(all) =>
            all.length === 0 ? (
              <EmptyState icon={<Puzzle />} title={copy.empty} action={add}>
                {copy.emptyBody}
              </EmptyState>
            ) : (
              <RowList>
                {all.map((plugin) => (
                  <PluginRow
                    key={plugin.id}
                    plugin={plugin}
                    show={(dialog) => setOpen({ dialog, id: plugin.id })}
                  />
                ))}
              </RowList>
            )
          }
        </Loaded>
      </MainColumn>
      {(adding || from.artifact) && (
        <AddPluginDialog
          from={from}
          added={(plugin) => {
            closeAdd();
            setOpen({ dialog: "test", id: plugin.id });
          }}
          close={closeAdd}
        />
      )}
      {shown && open?.dialog === "test" && (
        <TestDialog plugin={shown} close={close} />
      )}
      {shown && open?.dialog === "enable" && (
        <EnableDialog plugin={shown} close={close} />
      )}
      {shown && open?.dialog === "data" && (
        <PluginDataDialog plugin={shown} close={close} />
      )}
    </>
  );
}

function SourceName({ source }: { source: PluginSource }) {
  const copy = useCopy(text);
  switch (source.kind) {
    case "github":
      return (
        <a
          href={source.url}
          target="_blank"
          rel="noopener noreferrer"
          className="text-brand underline underline-offset-2"
        >
          {source.url.replace("https://github.com/", "")}
        </a>
      );
    case "marketplace":
      return copy.marketplace(source.plugin_id, source.version);
    case "artifact":
      return copy.artifact(source.artifact_id, source.version);
  }
}

function PluginRow({
  plugin,
  show,
}: {
  plugin: Plugin;
  show: (dialog: Open["dialog"]) => void;
}) {
  const copy = useCopy(text);
  const { nameOf } = usePeople();
  const { package: pack, enabled, keeps_data, last_check, saved_by } = plugin;
  const verdict = verdictOf(plugin);
  const servers = Object.keys(pack.servers);
  const facts: Fact[] = [
    [copy.source, <SourceName key="source" source={pack.source} />, true],
  ];
  if (pack.skills.length > 0) facts.push([copy.skills, pack.skills.join(", ")]);
  if (servers.length > 0) facts.push([copy.servers, servers.join(", ")]);
  if (pack.license) facts.push([copy.license, pack.license]);
  if (saved_by) facts.push([copy.savedBy, nameOf(saved_by)]);
  if (enabled)
    facts.push([copy.data, keeps_data ? copy.keepsData : copy.noData]);
  const action = (dialog: Open["dialog"], label: string, primary: boolean) => (
    <Button
      type="button"
      size="sm"
      variant={primary ? "default" : "outline"}
      aria-label={copy.label(label, pack.name)}
      onClick={() => show(dialog)}
    >
      {label}
    </Button>
  );
  return (
    <article className="grid min-w-0 gap-3 py-4">
      <header className="flex flex-wrap items-center gap-x-3 gap-y-2">
        <h2 className="min-w-0 text-[13px] font-semibold [overflow-wrap:anywhere]">
          {pack.name}{" "}
          {pack.version && (
            <span className="font-mono text-xs font-normal text-faint">
              {pack.version}
            </span>
          )}
        </h2>
        <StateBadge tone={enabled ? "brand" : "neutral"}>
          {enabled ? copy.enabled : copy.notEnabled}
        </StateBadge>
        <StateBadge tone={verdictTone[verdict]}>
          {copy.verdicts[verdict]}
        </StateBadge>
        <div className="ml-auto flex flex-wrap gap-2">
          {action("test", copy.test, !enabled && verdict !== "passed")}
          {enabled
            ? action("data", copy.manageData, false)
            : action("enable", copy.enable, verdict === "passed")}
        </div>
      </header>
      <Facts items={facts} />
      {last_check && (
        <Disclosure summary={copy.report}>
          <CheckReport check={last_check} />
        </Disclosure>
      )}
    </article>
  );
}
