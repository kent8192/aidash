import { localized } from "../ui";
import type { TestVerdict } from "./model";

export const pluginCopy = localized<{
  enabled: string;
  notEnabled: string;
  test: string;
  verdicts: Record<TestVerdict, string>;
  source: string;
  marketplace: (id: string, version: string) => string;
  artifact: (id: string, version: number) => string;
  authored: (digest: string) => string;
  skills: string;
  servers: string;
  license: string;
  savedBy: string;
  data: string;
  keepsData: string;
  noData: string;
  runTest: string;
  enable: string;
  manageData: string;
  disable: string;
  disableBody: string;
  report: string;
  label: (action: string, name: string) => string;
}>(
  {
    enabled: "Enabled",
    notEnabled: "Disabled",
    test: "Verification",
    verdicts: {
      untested: "Untested",
      passed: "Passed",
      failed: "Failed",
    },
    source: "Package source",
    marketplace: (id, version) => `Marketplace: ${id} (v${version})`,
    artifact: (id, version) => `Artifact: ${id} (v${version})`,
    authored: (digest) => `Written in the Configurator (${digest})`,
    skills: "Skills",
    servers: "MCP servers",
    license: "License",
    savedBy: "Registered by",
    data: "Persistence",
    keepsData: "Persisted across Runs",
    noData: "Isolated per Run",
    runTest: "Run test",
    enable: "Save & enable",
    manageData: "Manage storage",
    disable: "Disable",
    disableBody:
      "New Runs won't be able to load this Plugin. The pinned snapshot and stored data remain intact so you can re-enable it anytime.",
    report: "Latest test result",
    label: (action, name) => `${action} — ${name}`,
  },
  {
    enabled: "有効",
    notEnabled: "無効",
    test: "動作テスト",
    verdicts: {
      untested: "未テスト",
      passed: "テスト合格",
      failed: "テスト不合格",
    },
    source: "取得元",
    marketplace: (id, version) => `Marketplace: ${id}（v${version}）`,
    artifact: (id, version) => `成果物: ${id}（v${version}）`,
    authored: (digest) => `Configurator で作成（${digest}）`,
    skills: "スキル",
    servers: "MCP サーバー",
    license: "ライセンス",
    savedBy: "登録者",
    data: "データ保持",
    keepsData: "Run 間で永続化",
    noData: "Run ごとに分離",
    runTest: "テストを実行",
    enable: "保存して有効化",
    manageData: "保存データを管理",
    disable: "無効化",
    disableBody:
      "新規 Run からは利用できなくなります。固定パッケージと保存済みデータは残るため、いつでも再度有効化できます。",
    report: "直近のテスト結果",
    label: (action, name) => `${action}: ${name}`,
  },
);
