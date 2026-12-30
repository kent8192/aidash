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
    notEnabled: "Not enabled",
    test: "Test",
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
    runTest: "Test",
    enable: "Save and enable",
    manageData: "Manage data",
    disable: "Turn off",
    disableBody:
      "No new Run can use it. Its pinned copy and what it saved stay, so you can enable it again.",
    report: "Last test",
    label: (action, name) => `${action}: ${name}`,
  },
  {
    enabled: "有効",
    notEnabled: "未有効化",
    test: "検査",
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
    runTest: "検査する",
    enable: "保存して有効にする",
    manageData: "データを管理",
    disable: "無効にする",
    disableBody:
      "新しい Run では使えなくなります。固定版と保存済みのデータは残るので、あとからもう一度有効にできます。",
    report: "最後の検査",
    label: (action, name) => `${action}: ${name}`,
  },
);
