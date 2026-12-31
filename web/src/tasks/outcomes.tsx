import { useQuery } from "@tanstack/react-query";
import { Maximize2 } from "lucide-react";
import { useState, type ReactNode } from "react";
import { queries } from "../api/queries";
import type { CompletionCandidate, Judgment } from "../api/types";
import { Loaded } from "../components/form";
import {
  Disclosure,
  Hint,
  InspectorSection,
  Loading,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { MarkdownText } from "../file-preview/markdown-preview";
import { LivePreviewPanel } from "../live-preview/panel";
import { localized, Modal, useCopy } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { ArtifactList } from "./artifacts";
import { CandidateList, JudgmentRecords } from "./candidates";
import { judgmentsOf } from "./candidates-model";
import { useTask } from "./context";
import { ArtifactLinks } from "./message";
import { deliverableOf, latestWorkers } from "./model";

const text = localized(
  {
    outcomes: "Deliverables & Artifacts",
    noResult:
      "No Deliverable adopted yet. Only the independent Goal Judge can verify and accept a Completion Candidate.",
    noResultEnded:
      "This Task closed without an accepted Deliverable. Published Artifacts remain accessible as work in progress.",
    adopted: "Accepted Deliverable",
    readAll: "Expand",
    why: "Judgment rationale",
    candidates: "Completion Candidates",
    artifacts: "Artifacts",
    noArtifacts:
      "No Artifacts published yet. Published Artifact versions are immutable and shared across Participants.",
  },
  {
    outcomes: "成果物と判定結果",
    noResult:
      "最終成果物はまだ確定していません。独立したゴール判定が条件達成を確認した場合のみ採用されます。",
    noResultEnded:
      "このタスクは最終成果物が採用されないまま終了しました。公開済みの成果物は途中経過として閲覧できます。",
    adopted: "採用された最終成果物",
    readAll: "全文を表示",
    why: "採用理由",
    candidates: "完了候補",
    artifacts: "成果物",
    noArtifacts:
      "公開された成果物はまだありません。公開されたバージョンは不変として参加者間で共有されます。",
  },
);

/** What the Task has to show: its result, what was submitted and published. */
export const OutcomesSection = () => {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const candidates = useQuery(queries.candidates(workspace.id, task.id, open));
  const judgments = useQuery(queries.judgments(workspace.id, task.id, open));
  const artifacts = useQuery(queries.artifacts(workspace.id, task.id, open));
  const adopted = task.deliverable_candidate_id !== null;
  return (
    <InspectorSection title={copy.outcomes}>
      {!adopted && <Hint>{open ? copy.noResult : copy.noResultEnded}</Hint>}
      <Loaded query={candidates}>
        {(all) => (
          <Loaded query={judgments}>
            {(judged) => {
              const others = all.filter(
                ({ id }) => id !== task.deliverable_candidate_id,
              );
              return (
                <>
                  {adopted && (
                    <Deliverable
                      candidate={deliverableOf(task, all)}
                      judgments={judged}
                    />
                  )}
                  {others.length > 0 && (
                    <Part title={copy.candidates} count={others.length}>
                      <CandidateList candidates={all} judgments={judged} />
                    </Part>
                  )}
                </>
              );
            }}
          </Loaded>
        )}
      </Loaded>
      <Loaded query={artifacts}>
        {(published) => (
          <Part
            title={copy.artifacts}
            count={new Set(published.map(({ id }) => id)).size}
          >
            {published.length > 0 ? (
              <ArtifactList artifacts={published} />
            ) : (
              open && <Hint>{copy.noArtifacts}</Hint>
            )}
          </Part>
        )}
      </Loaded>
      {latestWorkers(task.runs).map(({ id }) => (
        <LivePreviewPanel key={id} run={id} />
      ))}
    </InspectorSection>
  );
};

const Part = ({
  title,
  count,
  children,
}: {
  title: string;
  count: number;
  children: ReactNode;
}) => {
  return (
    <div className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-2 pt-1.5">
      <h3 className="flex items-center gap-2 text-xs font-medium text-muted-foreground">
        {title}
        <span className="font-mono font-normal text-faint tabular">
          {count}
        </span>
      </h3>
      {children}
    </div>
  );
};

const Deliverable = ({
  candidate,
  judgments,
}: {
  candidate: CompletionCandidate | null;
  judgments: Judgment[];
}) => {
  const copy = useCopy(text);
  const [reading, setReading] = useState(false);
  // The submission was adopted after the list was last read.
  if (!candidate) return <Loading />;
  return (
    <article className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-2.5 rounded-md border border-success/40 bg-background p-3">
      <header className="flex flex-wrap items-center justify-between gap-2">
        <h3 className="text-xs font-semibold text-success">{copy.adopted}</h3>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          onClick={() => setReading(true)}
        >
          <Maximize2 aria-hidden />
          {copy.readAll}
        </Button>
      </header>
      <div className="max-h-72 min-w-0 overflow-y-auto">
        <MarkdownText source={candidate.answer_text} className="text-[13px]" />
      </div>
      <ArtifactLinks refs={candidate.artifact_versions} />
      <Disclosure summary={copy.why}>
        <JudgmentRecords judgments={judgmentsOf(candidate, judgments)} />
      </Disclosure>
      {reading && (
        <Modal title={copy.adopted} close={() => setReading(false)} wide>
          <MarkdownText source={candidate.answer_text} />
          <ArtifactLinks refs={candidate.artifact_versions} />
        </Modal>
      )}
    </article>
  );
};
