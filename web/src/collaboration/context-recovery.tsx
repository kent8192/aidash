import { Facts, Hint } from "../components/patterns";
import { useI18n } from "../ui";
import {
  contextFailureMessage,
  contextPauseReason,
  contextRetryFacts,
  exhaustedSummary,
  formatSummaryExhaustionFacts,
  type ContextRecoveryStateLike,
} from "./context-recovery-model";

export function ContextRecoveryDiagnostics({
  state,
  control,
}: {
  state: ContextRecoveryStateLike | null | undefined;
  control: string;
}) {
  const { locale } = useI18n();
  const reason = contextPauseReason(state, control);
  if (!reason) return null;
  const retries = contextRetryFacts(state, control, locale);
  const exhaustion = exhaustedSummary(state, control);
  return (
    <section
      aria-label={
        locale === "ja-JP"
          ? "コンテキスト復旧の診断"
          : "Context recovery diagnostics"
      }
      className="grid min-w-0 gap-2"
    >
      <Hint role="status">
        {contextFailureMessage(reason, exhaustion?.scope, locale)}
      </Hint>
      {retries.length > 0 && <Facts items={retries} />}
      {exhaustion && (
        <Facts items={formatSummaryExhaustionFacts(exhaustion, locale)} />
      )}
    </section>
  );
}
