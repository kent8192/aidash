import { useQuery } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { CheckCircle2, Maximize2, Plus } from "lucide-react";
import { useState } from "react";
import { queries } from "../api/queries";
import { Loaded } from "../components/form";
import { Button } from "../components/ui/button";
import { MarkdownText } from "../file-preview/markdown-preview";
import { formatDateTime } from "../format";
import { localized, Modal, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { useTask } from "./context";
import { ArtifactLinks } from "./message";
import { deliverableOf, endedAt } from "./model";

const text = localized(
  {
    regionLabel: "Task completion summary",
    title: "Task completed — Goal verified",
    completedAt: (time: string) => `Completed ${time}`,
    body: "The independent Goal Judge verified that all Goal conditions were met and adopted the final Deliverable.",
    viewAnswer: "View final answer",
    answerModalTitle: "Accepted Deliverable",
    newTask: "New Task",
  },
  {
    regionLabel: "タスク完了サマリー",
    title: "タスク完了 — ゴール達成が確認されました",
    completedAt: (time) => `${time} 完了`,
    body: "独立したゴール判定により達成条件の充足が確認され、最終成果物が確定しました。",
    viewAnswer: "最終回答を表示",
    answerModalTitle: "採用された最終成果物",
    newTask: "新規タスクを作成",
  },
);

/** That the Goal is met, and what came out of it; nothing for other Tasks. */
export const CompletedBanner = () => {
  const { task } = useTask();
  return task.status === "completed" ? <Summary /> : null;
};

const Summary = () => {
  const copy = useCopy(text);
  const { locale } = useI18n();
  const { workspace } = useWorkspace();
  const { task } = useTask();
  const candidates = useQuery(queries.candidates(workspace.id, task.id, false));
  const judgments = useQuery(queries.judgments(workspace.id, task.id, false));
  const [reading, setReading] = useState(false);
  const ended = judgments.data && endedAt(task, judgments.data);
  return (
    <section
      aria-label={copy.regionLabel}
      className="flex min-w-0 shrink-0 items-start gap-2.5 border-b border-success/30 bg-success-soft/60 px-4 py-2.5 md:px-6"
    >
      <CheckCircle2
        aria-hidden
        className="mt-px size-[18px] shrink-0 text-success"
      />
      <div className="grid min-w-0 flex-1 grid-cols-[minmax(0,1fr)] gap-1.5">
        <div className="flex flex-wrap items-baseline gap-x-3 gap-y-0.5">
          <h2 className="text-sm font-semibold text-foreground">
            {copy.title}
          </h2>
          {ended && (
            <time dateTime={ended} className="text-xs text-muted-foreground">
              {copy.completedAt(formatDateTime(ended, locale))}
            </time>
          )}
        </div>
        <p className="max-w-[72ch] text-xs leading-relaxed text-muted-foreground">
          {copy.body}
        </p>
        <Loaded query={candidates}>
          {(all) => {
            const deliverable = deliverableOf(task, all);
            return (
              <div className="flex min-w-0 flex-wrap items-center gap-x-2 gap-y-1.5 pt-0.5">
                {deliverable && (
                  <ArtifactLinks
                    refs={deliverable.artifact_versions}
                    // Many Artifacts must not push the work off the screen.
                    className="max-h-20 overflow-y-auto"
                  />
                )}
                {deliverable?.answer_text.trim() && (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    onClick={() => setReading(true)}
                  >
                    <Maximize2 aria-hidden />
                    {copy.viewAnswer}
                  </Button>
                )}
                <Button asChild variant="ghost" size="sm">
                  <Link
                    to="/w/$ws/tasks"
                    params={{ ws: workspace.id }}
                    search={{ new: true }}
                  >
                    <Plus aria-hidden />
                    {copy.newTask}
                  </Link>
                </Button>
                {reading && deliverable && (
                  <Modal
                    title={copy.answerModalTitle}
                    close={() => setReading(false)}
                    wide
                  >
                    <MarkdownText source={deliverable.answer_text} />
                    <ArtifactLinks refs={deliverable.artifact_versions} />
                  </Modal>
                )}
              </div>
            );
          }}
        </Loaded>
      </div>
    </section>
  );
};
