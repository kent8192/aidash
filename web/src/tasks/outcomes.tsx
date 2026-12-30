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
    outcomes: "Outcomes",
    noResult:
      "Nothing is adopted yet. Only the Goal judge, who takes no part in the work, decides that a submission meets the Goal.",
    noResultEnded:
      "This Task ended without an accepted result. Its Artifacts stay available as unfinished work.",
    adopted: "Adopted result",
    readAll: "Read in full",
    why: "Why it was accepted",
    candidates: "Completion Candidates",
    artifacts: "Artifacts",
    noArtifacts:
      "Nothing published yet. Agents publish here what others should use; a published version never changes.",
  },
  {
    outcomes: "成果",
    noResult:
      "まだ何も採用されていません。提出物がゴールを満たしたかどうかは、作業に参加しないゴール判定者だけが決めます。",
    noResultEnded:
      "このタスクは、結果が認められないまま終了しました。アーティファクトは未完成の作業として残ります。",
    adopted: "採用された成果物",
    readAll: "全文を読む",
    why: "採用された理由",
    candidates: "完了候補",
    artifacts: "アーティファクト",
    noArtifacts:
      "まだ何も公開されていません。エージェントは、ほかの人が使うものをここに公開します。公開した版は変わりません。",
  },
);

/** What the Task has to show: its result, what was submitted and published. */
export function OutcomesSection() {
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
}

function Part({
  title,
  count,
  children,
}: {
  title: string;
  count: number;
  children: ReactNode;
}) {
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
}

function Deliverable({
  candidate,
  judgments,
}: {
  candidate: CompletionCandidate | null;
  judgments: Judgment[];
}) {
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
}
