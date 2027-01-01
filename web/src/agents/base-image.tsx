import { NativeSelect } from "../components/ui/native-select";
import { Field, localized, useCopy } from "../ui";
import type { BaseImage } from "../api/types";

const copy = localized(
  {
    label: "Execution image",
    inherit: "Use each agent’s default",
    hint: "For internal model Runs. Additional images must be configured by the deployment administrator.",
  },
  {
    label: "実行イメージ",
    inherit: "各エージェントの既定値",
    hint: "内部モデルの Run に適用します。追加イメージは管理者による設定が必要です。",
  },
);

export const BaseImageField = ({
  value,
  override,
}: {
  value?: BaseImage;
  override?: boolean;
}) => {
  const text = useCopy(copy);
  return (
    <Field label={text.label} hint={text.hint}>
      <NativeSelect
        name="base_image"
        defaultValue={value ?? (override ? "" : "base")}
      >
        {override && <option value="">{text.inherit}</option>}
        <option value="base">Base</option>
        <option value="office">Office</option>
        <option value="browser">Browser</option>
        <option value="data-science">Data Science</option>
      </NativeSelect>
    </Field>
  );
};
