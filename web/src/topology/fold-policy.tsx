import { useI18n } from "../ui";
import type { FoldVerificationPolicy } from "../generated/models";

export function FoldPolicy({
  policy,
}: {
  policy?: FoldVerificationPolicy | null;
}) {
  const { t } = useI18n();
  if (!policy) return null;
  return (
    <div className="my-2 whitespace-pre-wrap break-words text-xs">
      <strong>{t("foldVerification")}</strong>
      {policy.command && (
        <p>
          {t("foldCommand")} · <code>{policy.command}</code>
        </p>
      )}
      {policy.integration_criteria && (
        <p>
          {t("foldCriteria")} · {policy.integration_criteria}
        </p>
      )}
    </div>
  );
}
