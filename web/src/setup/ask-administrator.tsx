import { CopyField } from "../components/copy-field";
import { Hint } from "../components/patterns";
import { Administrators } from "../tenants/administrators";
import { useTenant } from "../tenants/context";
import { connectionOrigin } from "../transport";
import { localized, useCopy } from "../ui";

const text = localized(
  {
    who: (names: string) =>
      `Contact a Tenant Owner or Administrator (${names}) to finish setup. Your draft will remain here in the meantime.`,
    message: "Request template",
    request: (tenant: string, link: string) =>
      `Hi — could you configure an API key Connection in ${tenant} so Agents can run? ${link}`,
  },
  {
    who: (names) =>
      `セットアップはテナントのオーナーまたは管理者（${names}）が行えます。入力中の内容はそのまま保持されます。`,
    message: "依頼メッセージ",
    request: (tenant, link) =>
      `${tenant} でエージェントを実行できるよう、API キー接続の設定をお願いできますか？ ${link}`,
  },
);

/** For a Member: who can set up what is missing, and what to send them. */
export const AskAdministrator = () => {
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
};
