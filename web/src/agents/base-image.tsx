import { NativeSelect } from "../components/ui/native-select";
import { Field, localized, useCopy } from "../ui";
import type { BaseImage, SelectableImage } from "../api/types";

const copy = localized(
  {
    label: "Base image",
    inherit: "Use each agent’s default",
    defaultOption: "Default (Base)",
    customTag: "Custom",
    noPython: "no Python",
    hint: "Applies to all Agent engines (internal Models and External Agents). Custom images must be approved for the Workspace.",
  },
  {
    label: "ベースイメージ",
    inherit: "各エージェントの既定値",
    defaultOption: "既定（Base）",
    customTag: "カスタム",
    noPython: "Python なし",
    hint: "すべてのエージェントエンジン（内部モデルおよび外部エージェント）に適用されます。カスタムイメージはワークスペースごとの承認が必要です。",
  },
);

const officialLabels: Record<string, string> = {
  base: "Base",
  office: "Office",
  browser: "Browser",
  "data-science": "Data Science",
};

const defaultOfficials = ["base", "office", "browser", "data-science"] as const;

export const BaseImageField = ({
  value,
  override,
  images,
  customNames,
}: {
  value?: BaseImage | null;
  override?: boolean;
  /** Selectable Workspace images returned by `GET /api/workspaces/{ws}/images`. */
  images?: readonly SelectableImage[];
  /** Custom image family names registered in the Tenant (for Agent definitions). */
  customNames?: readonly string[];
}) => {
  const text = useCopy(copy);
  const options: { value: string; label: string }[] = [];
  const seen = new Set<string>();

  if (images && images.length > 0) {
    for (const img of images) {
      if (seen.has(img.choice)) continue;
      seen.add(img.choice);
      const baseLabel =
        img.kind === "official"
          ? (officialLabels[img.choice] ?? img.name)
          : `${img.name} (${text.customTag})`;
      const suffix = img.has_python ? "" : ` — ${text.noPython}`;
      options.push({ value: img.choice, label: `${baseLabel}${suffix}` });
    }
  } else {
    for (const variant of defaultOfficials) {
      seen.add(variant);
      options.push({ value: variant, label: officialLabels[variant] });
    }
    for (const name of customNames ?? []) {
      const choice = name.startsWith("custom/") ? name : `custom/${name}`;
      if (seen.has(choice)) continue;
      seen.add(choice);
      options.push({
        value: choice,
        label: `${choice.replace(/^custom\//, "")} (${text.customTag})`,
      });
    }
  }

  if (value && !seen.has(value)) {
    options.push({
      value,
      label: value.startsWith("custom/")
        ? `${value.slice("custom/".length)} (${text.customTag})`
        : (officialLabels[value] ?? value),
    });
  }

  return (
    <Field label={text.label} hint={text.hint}>
      <NativeSelect name="base_image" defaultValue={value ?? ""}>
        <option value="">{override ? text.inherit : text.defaultOption}</option>
        {options.map((opt) => (
          <option key={opt.value} value={opt.value}>
            {opt.label}
          </option>
        ))}
      </NativeSelect>
    </Field>
  );
};
