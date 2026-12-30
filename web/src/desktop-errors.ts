import type { Locale } from "./ui.tsx";

/**
 * What the native side of the desktop app can say went wrong. It speaks
 * English; `desktop-tests/errors.spec.mjs` finds a text that is missing here.
 * `{}` stands for a part that differs.
 */
export const japaneseErrors: Record<string, string> = {
  // main.rs
  "Connection changed; operation cancelled":
    "接続先が変わったため、操作を取り消しました。",
  "Cannot open the system browser": "ブラウザーを開けませんでした。",
  "Sign in to this Deployment to open a File preview":
    "プレビューを開くには、このサーバーにサインインしてください。",
  "Enter a connection name of at most 80 characters":
    "名前は 80 文字以内で入力してください。",
  "Remove a saved connection before adding another (limit 32)":
    "保存できるサーバーは 32 件までです。追加する前に、使わないものを削除してください。",
  "Unknown connection": "このサーバーは保存されていません。",
  "Invalid authentication response; saved recovery credentials have been preserved":
    "サーバーの応答を認証に使えませんでした。保存してある認証情報は残っています。",
  "This Aidash server does not support desktop sign-in. Upgrade the server.":
    "このサーバーは、デスクトップアプリからのサインインに対応していません。サーバーを更新してください。",
  "Configure Google sign-in on the Aidash server first.":
    "先にサーバーで Google によるサインインを設定してください。",
  "Cannot bind the local sign-in callback":
    "サインインの結果を受け取る準備ができませんでした。",
  "Cannot read callback address":
    "サインインの結果を受け取るアドレスを確認できませんでした。",
  "Invalid desktop sign-in response":
    "サーバーの応答をサインインに使えませんでした。",

  // auth.rs
  "Cannot initialize secure HTTP": "安全な通信を準備できませんでした。",
  "Your saved Aidash session has expired or was revoked. Sign in again.":
    "セッションが終了しました。もう一度サインインしてください。",
  "Desktop refresh credentials require an HTTPS connection":
    "サインインを保存できるのは、HTTPS のサーバーだけです。",
  "Cannot reach Aidash. Check the connection and retry.":
    "Aidash に接続できませんでした。通信を確認して、もう一度お試しください。",
  "Aidash rejected the authentication request ({})":
    "サーバーが認証の要求を拒否しました（{}）。",
  "Incomplete Aidash response; retry the operation":
    "サーバーの応答が途中で切れました。もう一度お試しください。",
  "Aidash authentication response is too large":
    "サーバーの認証の応答が大きすぎます。",
  "Aidash returned an incompatible authentication response. Upgrade the server.":
    "サーバーの認証の応答を読み取れませんでした。サーバーを更新してください。",
  "Invalid sign-in URL": "サインインのアドレスが正しくありません。",
  "The server sign-in URL does not match this connection. Use the server's configured public origin.":
    "サインインのアドレスが、接続先と一致しません。サーバーに設定された公開アドレスで接続してください。",
  "Cannot receive browser sign-in":
    "ブラウザーからサインインの結果を受け取れませんでした。",
  "Cannot read browser callback":
    "ブラウザーから届いたサインインの結果を読み取れませんでした。",
  "Cannot acknowledge callback": "ブラウザーに応答を返せませんでした。",
  "Browser sign-in timed out. Please retry.":
    "サインインの待ち時間が過ぎました。もう一度お試しください。",
  "Sign-in cancelled by connection change":
    "接続先が変わったため、サインインを取り消しました。",

  // credentials.rs
  "Unlock your OS credential store and retry. Saved credentials have been preserved.":
    "OS のキーチェーンのロックを解除して、もう一度お試しください。保存してある認証情報は残っています。",
  "The OS credential store is unavailable. Unlock it and retry; no plaintext fallback is used.":
    "OS のキーチェーンを使えません。ロックを解除して、もう一度お試しください。暗号化せずに保存することはありません。",
  "Cannot decode the saved credential; it has been preserved":
    "保存してある認証情報を読み取れませんでした。情報は残っています。",
  "Credential worker failed": "認証情報を処理できませんでした。",
  "Persistent desktop sign-in requires an HTTPS connection":
    "サインインを保存できるのは、HTTPS のサーバーだけです。",
  "Cannot encode credential": "認証情報を保存できませんでした。",

  // profiles.rs
  "Enter a valid Aidash origin URL":
    "Aidash サーバーの URL を正しく入力してください。",
  "HTTP IPv6 origins are unsupported by the desktop WebView. Use http://localhost, http://127.0.0.1, or an HTTPS origin with a valid certificate":
    "IPv6 のアドレスには HTTP で接続できません。http://localhost か http://127.0.0.1、または有効な証明書がある HTTPS のアドレスを使ってください。",
  "Use an HTTPS origin (HTTP is allowed only for localhost or 127.0.0.1), without a path or credentials":
    "HTTPS の URL を、パスや認証情報を付けずに入力してください。HTTP を使えるのは localhost と 127.0.0.1 だけです。",
  "Cannot read saved connections; the file has been preserved":
    "保存してあるサーバーの一覧を読み取れませんでした。ファイルは残っています。",
  "Cannot read saved connections":
    "保存してあるサーバーの一覧を読み取れませんでした。",
  "Invalid saved connection; the file has been preserved":
    "保存してあるサーバーの一覧に、使えないものが含まれています。ファイルは残っています。",
  "Invalid configuration directory":
    "設定を保存するフォルダーが正しくありません。",
  "Cannot create the connections directory":
    "設定を保存するフォルダーを作成できませんでした。",
  "Cannot save connections": "サーバーの一覧を保存できませんでした。",
  "Cannot encode connections": "サーバーの一覧を保存できませんでした。",
  "Cannot replace the connections file":
    "サーバーの一覧を保存できませんでした。",
  "Choose an Aidash connection": "接続するサーバーを選んでください。",

  // preview.rs
  "Aidash rejected the preview availability request ({})":
    "サーバーがプレビューの確認を拒否しました（{}）。",
  "Aidash preview availability response is too large":
    "プレビューについての応答が大きすぎます。",
  "Aidash returned incompatible preview availability. Upgrade the server.":
    "プレビューについての応答を読み取れませんでした。サーバーを更新してください。",
  "This Deployment has no preview domain":
    "このサーバーには、プレビュー用のドメインが設定されていません。",
  "Invalid preview URL": "プレビューの URL が正しくありません。",
  "Preview URLs must use HTTPS": "プレビューの URL は HTTPS だけです。",
  "Preview URLs must not carry credentials":
    "プレビューの URL に認証情報を含めることはできません。",
  "Preview URL has no host": "プレビューの URL にホスト名がありません。",
  "Preview URL is not on the configured preview domain":
    "プレビューの URL が、設定されたプレビュー用のドメインのものではありません。",
  "Preview URL is not a ticket":
    "プレビューの URL は、このサーバーが発行したものではありません。",

  // plan_connections.rs
  "Plan authorization cancelled":
    "ChatGPT プランへのサインインを取り消しました。",
  "Plan authorization timed out. Please retry.":
    "ChatGPT プランへのサインインの待ち時間が過ぎました。もう一度お試しください。",
  "Cannot bind the Plan callback listener":
    "ChatGPT プランへのサインインの結果を受け取る準備ができませんでした。",
  "Cannot read Plan callback address":
    "ChatGPT プランへのサインインの結果を受け取るアドレスを確認できませんでした。",
  "Cancel an existing Plan authorization before starting another":
    "ChatGPT プランへのサインインがすでに進行中です。取り消してから、もう一度始めてください。",
  "Plan authorization already waiting":
    "ChatGPT プランへのサインインは、すでに結果を待っています。",
  "Invalid OpenAI Plan authorization URL for this listener":
    "ChatGPT プランへのサインインのアドレスが正しくありません。",
  "Cannot receive Plan callback":
    "ChatGPT プランへのサインインの結果を受け取れませんでした。",

  // external_agent_sign_in.rs
  "External Agent sign-in cancelled":
    "外部エージェントへのサインインを取り消しました。",
  "External Agent sign-in timed out. Please retry.":
    "外部エージェントへのサインインの待ち時間が過ぎました。もう一度お試しください。",
  PORT_IN_USE:
    "サインインの結果を受け取るポートを、ほかのプログラムが使っています。",
  "Invalid External Agent authorization URL":
    "外部エージェントへのサインインのアドレスが正しくありません。",
  "Cannot bind the External Agent callback listener":
    "外部エージェントへのサインインの結果を受け取る準備ができませんでした。",
  "Cancel an existing External Agent sign-in before starting another":
    "外部エージェントへのサインインがすでに進行中です。取り消してから、もう一度始めてください。",
  "Cannot receive External Agent callback":
    "外部エージェントへのサインインの結果を受け取れませんでした。",

  // notices.rs
  "Cannot show the notification": "通知を表示できませんでした。",
};
/** The one text that is a code rather than words. */
const PORT_IN_USE =
  "Another program uses the port that receives the result of the sign-in.";

/** Puts an error of the native side into the language of the interface. */
export function explainNative(message: string, locale: Locale): string {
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
}
