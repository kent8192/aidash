import type { Locale } from "./ui.tsx";

/**
 * What the native side of the desktop app can say went wrong. It speaks
 * English; `desktop-tests/errors.spec.mjs` finds a text that is missing here.
 * `{}` stands for a part that differs.
 */
export const japaneseErrors: Record<string, string> = {
  // main.rs
  "Server connection changed; request cancelled.":
    "接続先サーバーが切り替わったため、処理をキャンセルしました。",
  "Unable to launch the default web browser.":
    "既定のブラウザを起動できませんでした。",
  "Sign in to this server before opening a file preview.":
    "ファイルプレビューを開くには、このサーバーへサインインしてください。",
  "Server name must be 80 characters or fewer.":
    "接続名は 80 文字以内で入力してください。",
  "Maximum of 32 saved servers reached. Remove one before adding another.":
    "保存できる接続先の上限（32 件）に達しています。不要な接続先を削除してから追加してください。",
  "Selected server profile was not found.":
    "指定された接続先が見つかりません。",
  "Unrecognized authentication response; saved recovery credentials remain intact.":
    "認証応答を処理できませんでした。保存済みの復旧用認証情報は保持されています。",
  "This server doesn't support desktop sign-in yet. Upgrade Aidash Server to continue.":
    "この Aidash サーバーはデスクトップサインインに対応していません。サーバーを最新版に更新してください。",
  "Enable Google sign-in on the Aidash server before connecting.":
    "先に Aidash サーバー側で Google サインインを有効化してください。",
  "Failed to start local sign-in callback listener.":
    "サインイン用ローカルコールバックの待機に失敗しました。",
  "Unable to determine local callback address.":
    "コールバック用アドレスの取得に失敗しました。",
  "Received a malformed desktop sign-in payload from the server.":
    "サーバーから不正なデスクトップサインイン応答が返されました。",

  // auth.rs
  "Failed to initialize HTTPS transport client.":
    "HTTPS 通信クライアントの初期化に失敗しました。",
  "Your Aidash session expired or was revoked. Please sign in again.":
    "保存済みの Aidash セッションが期限切れまたは失効しました。再度サインインしてください。",
  "Persisting desktop refresh credentials requires an HTTPS server.":
    "サインイン状態を保持するには HTTPS 接続が必要です。",
  "Unable to reach the Aidash server. Check your network and try again.":
    "Aidash サーバーに到達できません。ネットワーク接続を確認して再試行してください。",
  "Server rejected authentication ({}).":
    "サーバーが認証リクエストを拒否しました（{}）。",
  "Server response ended prematurely. Please retry.":
    "サーバーからの応答が途中で中断されました。もう一度お試しください。",
  "Authentication payload exceeded the maximum allowed size.":
    "サーバーからの認証応答が許容サイズを超えています。",
  "Server returned an incompatible authentication format. Upgrade Aidash Server.":
    "サーバーの認証応答形式に互換性がありません。サーバーを更新してください。",
  "Malformed sign-in URL.": "サインイン URL の形式が正しくありません。",
  "Sign-in URL doesn't match this server's origin. Connect using the server's configured public URL.":
    "サインイン URL が接続先と一致しません。サーバーに設定された公開オリジンを使用してください。",
  "Failed to receive sign-in completion from browser.":
    "ブラウザからのサインイン完了通知を受信できませんでした。",
  "Unable to read browser callback parameters.":
    "ブラウザからのコールバックデータを読み取れませんでした。",
  "Failed to send confirmation response to browser.":
    "ブラウザへのコールバック応答に失敗しました。",
  "Browser sign-in timed out. Please try again.":
    "ブラウザでのサインインがタイムアウトしました。もう一度お試しください。",
  "Sign-in cancelled because the active server changed.":
    "接続先の変更に伴いサインインをキャンセルしました。",

  // credentials.rs
  "Unlock your OS keychain and retry. Existing credentials were kept intact.":
    "OS のキーチェーンをロック解除して再試行してください。保存済みの認証情報は保持されています。",
  "OS keychain is unavailable. Unlock it and retry (Aidash never falls back to plaintext storage).":
    "OS のキーチェーンが利用できません。ロック解除後に再試行してください（平文での保存は行いません）。",
  "Couldn't decode stored credential; existing entry was preserved.":
    "保存済みの認証情報を復号できませんでした。既存データはそのまま保持されています。",
  "Background credential helper encountered an error.":
    "認証情報処理ワーカーでエラーが発生しました。",
  "Saving desktop sign-in across restarts requires HTTPS.":
    "永続的なデスクトップサインインには HTTPS 接続が必要です。",
  "Failed to serialize credential for storage.":
    "認証情報のシリアライズに失敗しました。",

  // profiles.rs
  "Enter a valid Aidash server URL.":
    "有効な Aidash サーバーのオリジン URL を入力してください。",
  "HTTP IPv6 addresses aren't supported in the desktop WebView. Use http://localhost, http://127.0.0.1, or HTTPS.":
    "デスクトップ WebView では HTTP の IPv6 オリジンを利用できません。http://localhost、http://127.0.0.1、または有効な証明書を持つ HTTPS オリジンを指定してください。",
  "Use an HTTPS origin without paths or credentials (HTTP is permitted only for localhost or 127.0.0.1).":
    "パスや認証情報を含まない HTTPS オリジンを入力してください（HTTP は localhost または 127.0.0.1 のみ許可されます）。",
  "Unable to read saved servers; existing config file was preserved.":
    "保存済みの接続先設定を読み込めませんでした。設定ファイルはそのまま保持されています。",
  "Unable to read saved server list.":
    "保存済みの接続先一覧を読み込めませんでした。",
  "Saved server configuration is invalid; original file was preserved.":
    "保存済みの接続先データに不正な項目があります。設定ファイルはそのまま保持されています。",
  "App configuration directory path is invalid.":
    "設定ディレクトリのパスが不正です。",
  "Unable to create directory for saved server profiles.":
    "接続先設定用ディレクトリを作成できませんでした。",
  "Failed to write server profile configuration.":
    "接続先一覧の保存に失敗しました。",
  "Failed to serialize server profile list.":
    "接続先一覧のエンコードに失敗しました。",
  "Failed to update saved server profiles file.":
    "接続先設定ファイルの更新に失敗しました。",
  "Select an Aidash server to connect to.":
    "接続先の Aidash サーバーを選択してください。",

  // preview.rs
  "Server rejected preview availability check ({}).":
    "プレビュー利用可否の確認がサーバーに拒否されました（{}）。",
  "Preview availability payload exceeded the size limit.":
    "プレビュー設定の応答データが許容サイズを超えています。",
  "Server returned an incompatible preview configuration. Upgrade Aidash Server.":
    "プレビュー設定の応答形式に互換性がありません。サーバーを更新してください。",
  "This server doesn't have a preview domain configured.":
    "このサーバーにはプレビュー用ドメインが設定されていません。",
  "Malformed preview URL.": "プレビュー URL が不正です。",
  "Preview URLs require HTTPS.":
    "プレビュー URL は HTTPS である必要があります。",
  "Preview URLs cannot contain embedded credentials.":
    "プレビュー URL に認証情報を含めることはできません。",
  "Preview URL is missing a hostname.":
    "プレビュー URL にホスト名が含まれていません。",
  "Preview URL doesn't match this server's configured preview domain.":
    "プレビュー URL が設定済みのプレビュードメインと一致しません。",
  "Preview URL doesn't contain a valid ticket.":
    "プレビュー URL に有効なチケットが含まれていません。",

  // plan_connections.rs
  "ChatGPT Plan authorization was cancelled.":
    "ChatGPT Plan の認証をキャンセルしました。",
  "ChatGPT Plan authorization timed out. Please try again.":
    "ChatGPT Plan の認証がタイムアウトしました。もう一度お試しください。",
  "Failed to start local callback listener for ChatGPT Plan.":
    "ChatGPT Plan 認証用コールバックの待機に失敗しました。",
  "Unable to determine local callback address for ChatGPT Plan.":
    "ChatGPT Plan 認証用コールバックアドレスを取得できませんでした。",
  "A ChatGPT Plan authorization is already in progress. Cancel it before starting a new one.":
    "別の ChatGPT Plan 認証が進行中です。先にキャンセルしてから再実行してください。",
  "Already waiting for a ChatGPT Plan authorization callback.":
    "ChatGPT Plan の認証応答をすでに待機しています。",
  "OpenAI Plan authorization URL doesn't match this listener.":
    "このリスナーに対して無効な OpenAI Plan 認証 URL です。",
  "Failed to receive ChatGPT Plan authorization callback.":
    "ChatGPT Plan の認証コールバックを受信できませんでした。",

  // external_agent_sign_in.rs
  "External Agent sign-in was cancelled.":
    "外部エージェントへのサインインをキャンセルしました。",
  "External Agent sign-in timed out. Please try again.":
    "外部エージェントへのサインインがタイムアウトしました。もう一度お試しください。",
  PORT_IN_USE:
    "サインイン用コールバックポートが他のプロセスに使用されています。",
  "Malformed External Agent authorization URL.":
    "外部エージェントの認証 URL が不正です。",
  "Failed to start local callback listener for External Agent sign-in.":
    "外部エージェント認証用コールバックの待機に失敗しました。",
  "An External Agent sign-in is already in progress. Cancel it first.":
    "別の外部エージェントサインインが進行中です。先にキャンセルしてから再実行してください。",
  "Failed to receive External Agent sign-in callback.":
    "外部エージェントの認証コールバックを受信できませんでした。",

  // notices.rs
  "Unable to display OS notification.": "OS 通知を表示できませんでした。",
};
/** The one text that is a code rather than words. */
const PORT_IN_USE =
  "The local callback port required for sign-in is already occupied by another process.";

/** Puts an error of the native side into the language of the interface. */
export const explainNative = (message: string, locale: Locale): string => {
  if (locale === "en-US")
    return message === "PORT_IN_USE" ? PORT_IN_USE : message;
  const known = japaneseErrors[message];
  if (known) return known;
  for (const [english, japanese] of Object.entries(japaneseErrors)) {
    const [before, after] = english.split("{}");
    if (
      after !== undefined &&
      message.startsWith(before) &&
      message.endsWith(after)
    )
      return japanese.replace("{}", () =>
        message.slice(before.length, message.length - after.length),
      );
  }
  return message;
};
