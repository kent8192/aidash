import { CopyField } from "../components/copy-field";
import { Hint } from "../components/patterns";
import { Administrators } from "../tenants/administrators";
import { useTenant } from "../tenants/context";
import { connectionOrigin } from "../transport";
import { localized, useCopy } from "../ui";

const text = localized(
  {
    who: (names: string) =>
      `An Owner or Administrator can set this up: ${names}. What you wrote stays here until then.`,
    message: "Message for them",
    request: (tenant: string, link: string) =>
      `Could you set up an Agent in ${tenant}? It needs a Connection with an API key: ${link}`,
  },
  {
    who: (names) =>
      `設定できるのは、オーナーと管理者です（${names}）。書いた内容は、それまでここに残ります。`,
    message: "送る文面",
    request: (tenant, link) =>
      `${tenant} でエージェントを使えるように、API キーの接続を登録してもらえますか？ ${link}`,
  },
);

/** For a Member: who can set up what is missing, and what to send them. */
export function AskAdministrator() {
  const copy = useCopy(text);
  const { tenant } = useTenant();
  const link = `${connectionOrigin()}/t/${tenant.id}/registry?kind=connections`;
  return (
    <>
      <Administrators>
        {(names) => <Hint>{copy.who(names)}</Hint>}
      </Administrators>
      <CopyField
        label={copy.message}
        value={copy.request(tenant.label, link)}
      />
    </>
  );
}
