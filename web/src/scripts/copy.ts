import type { ScriptReplay } from "../api/types";
import { localized } from "../ui";
import { calledService, type ScriptEffect } from "./model";

type Words = {
  effects: Record<ScriptEffect, string>;
  calls: (connection: string) => string;
  mayDo: string;
  nothing: string;
  lost: string;
  replay: Record<ScriptReplay, string>;
};
/** Words for what a Script may do, and for a call whose answer was lost. */
export const scriptWords = localized<Words>(
  {
    effects: {
      "records:read": "Read Collection Records",
      "records:write": "Create & update Records",
      "aidash:tasks": "Read Tasks & Artifacts",
      "aidash:files": "Read Workspace files",
      "aidash:members": "Read Workspace members",
      "aidash:agents": "Read Agents",
      "aidash:duties": "Read Duties",
      "aidash:usage": "Read usage metrics",
      "scripts:invoke": "Invoke other Script tools",
    },
    calls: (connection) => `Call ${connection}`,
    mayDo: "Permitted Workspace capabilities",
    nothing: "None — operates strictly on input arguments.",
    lost: "On lost response",
    replay: {
      read_only: "Safe to retry (read-only)",
      idempotent: "Safe to retry (idempotent)",
      unsafe: "Pause for human confirmation",
    },
  },
  {
    effects: {
      "records:read": "レコードの読み取り",
      "records:write": "レコードの作成・更新",
      "aidash:tasks": "タスク・成果物の読み取り",
      "aidash:files": "ワークスペースファイルの読み取り",
      "aidash:members": "メンバー一覧の読み取り",
      "aidash:agents": "エージェント情報の読み取り",
      "aidash:duties": "定期タスク情報の読み取り",
      "aidash:usage": "利用状況の読み取り",
      "scripts:invoke": "他スクリプトツールの呼び出し",
    },
    calls: (connection) => `${connection} を呼び出し`,
    mayDo: "ワークスペース内で許可する権限",
    nothing: "なし（入力データのみを処理）",
    lost: "応答が途絶えたときの動作",
    replay: {
      read_only: "自動で再試行（読み取り専用）",
      idempotent: "自動で再試行（冪等な処理）",
      unsafe: "手動確認を待つ（再実行しない）",
    },
  },
);

/** All that a Script may do; an effect without words of its own still shows. */
export const effectsText = (words: Words, effects: string[] = []): string => {
  const names = effects.map((effect) => {
    const connection = calledService(effect);
    return connection === null
      ? (words.effects[effect as ScriptEffect] ?? effect)
      : words.calls(connection);
  });
  return names.join(" · ") || words.nothing;
};
