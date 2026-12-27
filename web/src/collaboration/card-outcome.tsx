import type { CardOutcomeSummary, KanbanCard } from "../generated/models";
import { formatCredits } from "../budgets-model";
import { useI18n } from "../ui";

type Translate = (key: string) => string;

function spend(item: KanbanCard | CardOutcomeSummary, t: Translate) {
  if (item.flow_spend_nanocredits == null) return;
  const limit = item.budget_limit_nanocredits;
  return (
    [
      formatCredits(item.flow_spend_nanocredits),
      limit == null ? null : formatCredits(limit),
    ]
      .filter(Boolean)
      .join(" / ") +
    " " +
    t("budgetCredits")
  );
}

function verdict(item: KanbanCard | CardOutcomeSummary, t: Translate) {
  const goal = item.goal_verdict;
  if (!goal) return;
  return [
    t("outcomeGoal") + " · " + t("outcome_" + goal.verdict),
    goal.distinct_judge_family == null
      ? null
      : t(goal.distinct_judge_family ? "judgeDistinct" : "judgeSame"),
  ]
    .filter(Boolean)
    .join(" · ");
}

export function OutcomeBadges({ card }: { card: KanbanCard }) {
  const { t } = useI18n();
  const labels = [
    card.your_turn_reason && t("turn_" + card.your_turn_reason),
    card.changed_file_count != null &&
      t("outcomeFiles") + " " + card.changed_file_count,
    card.fold_status && t("fold_" + card.fold_status),
    verdict(card, t),
    spend(card, t),
  ];
  return (
    <>
      {labels.map(
        (label) =>
          label && (
            <span
              className="w-fit rounded border border-border bg-muted/30 px-2 py-0.5 text-xs"
              key={label}
            >
              {label}
            </span>
          ),
      )}
    </>
  );
}

export function CardOutcome({ outcome }: { outcome: CardOutcomeSummary }) {
  const { t, locale } = useI18n();
  const {
    file_deltas: files,
    evidence,
    fold_verification: fold,
    completion_review: review,
  } = outcome;
  const credits = spend(outcome, t);
  return (
    <dl className="grid gap-2 break-words text-xs [overflow-wrap:anywhere] [&_dt]:font-semibold">
      <div>
        <dt>
          {outcome.card_number != null && `T-${outcome.card_number} · `}
          {t("outcomeRevision")} {outcome.root_task_revision}
        </dt>
        <dd className="font-mono text-muted-foreground">
          {outcome.root_task_id}
        </dd>
      </div>
      <div>
        <dt>{t("outcomeGoal")}</dt>
        <dd className="whitespace-pre-wrap">
          {outcome.goal || outcome.failure_premise || "—"}
        </dd>
        {outcome.goal && outcome.failure_premise && (
          <dd>{outcome.failure_premise}</dd>
        )}
      </div>
      <div>
        <dt>
          {t("outcomeFiles")}
          {files.fold_status && " · " + t("fold_" + files.fold_status)}
        </dt>
        <dd>
          {t("delta_added")} {files.added} · {t("delta_modified")}{" "}
          {files.modified} · {t("delta_deleted")} {files.deleted}
        </dd>
        {files.top_paths?.map((file) => (
          <dd key={JSON.stringify([file.drive, file.path, file.kind])}>
            {t("delta_" + file.kind)} · {file.drive || "Fold"} ·{" "}
            <code>{file.path}</code>
            {file.summary && " · " + file.summary}
          </dd>
        ))}
      </div>
      <div>
        <dt>{t("outcomeEvidence")}</dt>
        <dd>
          {t("outcomePassed")} {evidence.passed} · {t("outcomeFailed")}{" "}
          {evidence.failed} · {t("pending")} {evidence.pending}
        </dd>
        {evidence.details?.map((detail, i) => (
          <dd key={i}>{detail}</dd>
        ))}
        {outcome.goal_verdict && (
          <dd>
            {verdict(outcome, t)}
            {outcome.goal_verdict.judge_model &&
              " · " + outcome.goal_verdict.judge_model}
          </dd>
        )}
        {outcome.goal_reason && <dd>{outcome.goal_reason}</dd>}
        {fold && (
          <>
            <dd>
              {t("foldVerification")} · {t("verify_" + fold.status)} ·{" "}
              {t("outcomeAttempts")} {fold.attempt_count}
            </dd>
            {fold.command_passed != null && (
              <dd>
                {t("foldCommand")} ·{" "}
                {t(fold.command_passed ? "outcomePassed" : "outcomeFailed")}
              </dd>
            )}
            {fold.integration_verdict && (
              <dd>
                {t("foldCriteria")} · {t("outcome_" + fold.integration_verdict)}
              </dd>
            )}
            {fold.detail && <dd>{fold.detail}</dd>}
          </>
        )}
      </div>
      {credits && (
        <div>
          <dt>{t("outcomeSpend")}</dt>
          <dd>
            {credits}
            {outcome.budget_scope &&
              " · " + t("budgetScope_" + outcome.budget_scope)}
          </dd>
        </div>
      )}
      <div>
        <dt>{t("outcomePrior")}</dt>
        {outcome.prior_space_base_version_id && (
          <dd>Space Base · {outcome.prior_space_base_version_id}</dd>
        )}
        {outcome.prior_drive_versions?.map((drive) => (
          <dd key={drive.drive_id}>
            {drive.drive_name} ·{" "}
            {drive.version_number != null && `v${drive.version_number} `}
            {drive.version_id ?? (drive.version_number == null ? "—" : "")}
          </dd>
        ))}
        {!outcome.prior_space_base_version_id &&
          !outcome.prior_drive_versions?.length && <dd>—</dd>}
      </div>
      <div>
        <dt>{t("completionReview")}</dt>
        <dd>
          {t(
            outcome.completion_review_enabled ? "reviewRequired" : "reviewOff",
          )}
        </dd>
        {review && (
          <>
            <dd>
              {[
                t("review_" + review.status),
                review.decided_by,
                review.decided_at &&
                  new Date(review.decided_at).toLocaleString(locale),
              ]
                .filter(Boolean)
                .join(" · ")}
            </dd>
            {review.expected_space_base_version_id && (
              <dd>
                {t("reviewBase")} · {review.expected_space_base_version_id}
              </dd>
            )}
            {review.detail && <dd>{review.detail}</dd>}
          </>
        )}
      </div>
    </dl>
  );
}
