import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { apiFetch, transportGeneration } from "../transport";
import type {
  CardCompletionReview,
  PendingCompletionReview,
} from "../generated/models";
import { useI18n, Field } from "../ui";
import { Alert } from "../components/patterns";
import { Button } from "../components/ui/button";
import { Textarea } from "../components/ui/textarea";

export function useCompletionReviews(enabled: boolean) {
  return useQuery({
    queryKey: ["completion-reviews", transportGeneration()],
    queryFn: ({ signal }) =>
      apiFetch<PendingCompletionReview[]>("/api/completion-reviews", {
        signal,
      }),
    enabled,
    refetchInterval: enabled ? 5000 : false,
    retry: false,
  });
}

export function ReviewActions({
  review,
  threadId,
}: {
  review: CardCompletionReview;
  threadId: string;
}) {
  const { t } = useI18n();
  const [feedback, setFeedback] = useState("");
  const client = useQueryClient();
  const decide = useMutation({
    mutationFn: (action: "approve" | "request_changes") =>
      apiFetch<CardCompletionReview>(
        "/api/completion-reviews/" +
          encodeURIComponent(review.review_id) +
          "/decide",
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify({
            action,
            expected_revision: review.thread_revision,
            ...(action === "request_changes" && { feedback: feedback.trim() }),
          }),
        },
      ),
    onSuccess: (result) => {
      toast(t("review_" + result.status), {
        description: result.detail ?? undefined,
      });
    },
    onSettled: () =>
      Promise.all(
        [
          ["state"],
          ["completion-reviews"],
          ["thread", threadId],
          ["kanban"],
          ["kanban-first-page"],
        ].map((queryKey) => client.invalidateQueries({ queryKey })),
      ),
  });
  if (!["pending", "conflict", "verification_failed"].includes(review.status))
    return null;
  const disabled = decide.isPending || decide.isSuccess;
  return (
    <div className="grid gap-2">
      <p className="text-xs">{t("reviewExplanation")}</p>
      <Field label={t("reviewFeedback")}>
        <Textarea
          disabled={disabled}
          rows={2}
          value={feedback}
          onChange={(e) => setFeedback(e.target.value)}
        />
      </Field>
      <div className="flex flex-wrap gap-2">
        <Button
          type="button"
          size="sm"
          disabled={disabled || !feedback.trim()}
          variant="outline"
          onClick={() => decide.mutate("request_changes")}
        >
          {t("reviewChanges")}
        </Button>
        {review.status === "pending" && (
          <Button
            type="button"
            size="sm"
            disabled={disabled || !!feedback.trim()}
            onClick={() => decide.mutate("approve")}
          >
            {t("reviewApprove")}
          </Button>
        )}
      </div>
      {decide.isError && <Alert>{decide.error.message}</Alert>}
    </div>
  );
}

export function ThreadReviewActions({
  review,
  threadId,
}: {
  review: CardCompletionReview;
  threadId: string;
}) {
  const inbox = useCompletionReviews(false);
  if (
    inbox.isError ||
    !inbox.data?.some(
      (item) =>
        item.thread_id === threadId && item.review_id === review.review_id,
    )
  )
    return null;
  return <ReviewActions review={review} threadId={threadId} />;
}
