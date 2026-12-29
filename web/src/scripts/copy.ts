import type { ScriptReplay } from "../api/types";
import { localized } from "../ui";
import type { ScriptEffect } from "./model";

/** Words for what a Script may do, and for a call whose answer was lost. */
export const scriptWords = localized<{
  effects: Record<ScriptEffect, string>;
  mayDo: string;
  nothing: string;
  lost: string;
  replay: Record<ScriptReplay, string>;
}>(
  {
    effects: {
      "records:read": "Read Records",
      "records:write": "Create and change Records",
      "aidash:tasks": "Read Tasks and Artifacts",
      "aidash:files": "Read files",
      "aidash:members": "Read the list of Members",
      "aidash:agents": "Read Agents",
      "aidash:duties": "Read Duties",
      "aidash:usage": "Read usage",
    },
    mayDo: "What it may do in this Workspace",
    nothing: "Nothing. It works only with its input.",
    lost: "When an answer is lost",
    replay: {
      read_only: "Run it again: it changes nothing",
      idempotent: "Run it again: it takes effect once",
      unsafe: "Wait until a person decides",
    },
  },
  {
    effects: {
      "records:read": "レコードを読む",
      "records:write": "レコードを作成・変更する",
      "aidash:tasks": "タスクとアーティファクトを読む",
      "aidash:files": "ファイルを読む",
      "aidash:members": "メンバーの一覧を読む",
      "aidash:agents": "エージェントを読む",
      "aidash:duties": "職務を読む",
      "aidash:usage": "使用量を読む",
    },
    mayDo: "このワークスペースで許可する操作",
    nothing: "なし（入力だけを使います）",
    lost: "応答が失われたとき",
    replay: {
      read_only: "もう一度実行する（何も変更しない）",
      idempotent: "もう一度実行する（効果は 1 回分だけ）",
      unsafe: "人が決めるまで実行しない",
    },
  },
);
