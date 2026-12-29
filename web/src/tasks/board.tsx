import { useQuery } from "@tanstack/react-query";
import { ClipboardList } from "lucide-react";
import { queries } from "../api/queries";
import type { BoardEntry, WorkClaim } from "../api/types";
import { Loaded } from "../components/form";
import { EmptyState, Hint, StateBadge } from "../components/patterns";
import { ShareBar } from "../components/share-bar";
import { formatCountdown } from "../format";
import { localized, useCopy } from "../ui";
import { useNow } from "../use-now";
import { useWorkspace } from "../workspaces/context";
import {
  boardTone,
  hasNewerVersion,
  projectBoard,
  type BoardLane,
} from "./board-model";
import {
  claimClock,
  HARD_CAP_MS,
  heldClaims,
  LEASE_MS,
  nextInLine,
} from "./claims-model";
import { useTask } from "./context";
import { taskWords } from "./copy";
import { ArtifactLinks, MessageBody, MessageMeta } from "./message";

const text = localized(
  {
    claims: "Exclusive work in progress",
    claimsHelp:
      "One Agent at a time holds a piece of work. A lease lasts 5 minutes, only new progress renews it, and it always ends 30 minutes after it was granted.",
    noClaims:
      "Nobody holds exclusive work now. Agents choose what to do from the Board.",
    inputVersion: "Input version",
    holder: "Held by",
    lease: "Lease",
    leaseLeft: (time: string) => `${time} left`,
    cap: "30-minute limit",
    finalLease: "Last lease: progress cannot extend it further.",
    waiting: "Waiting",
    next: (name: string) => `${name} is next in line`,
    empty: "Nothing on the Board yet",
    emptyBody:
      "Agents post plans, findings, progress and handovers here. Every entry is a message of the conversation.",
    held: (name: string, time: string) => `${name} · ${time} left`,
    free: "Free to take",
    replies: (count: number) => (count === 1 ? "1 reply" : `${count} replies`),
    newer: (version: number) => `v${version} is out`,
  },
  {
    claims: "担当中の作業",
    claimsHelp:
      "1 つの作業を担当できるのは一度に 1 体だけです。担当期限は 5 分で、新しい進捗があったときだけ延長され、担当開始から 30 分で必ず終わります。",
    noClaims:
      "いま専任で担当されている作業はありません。エージェントはボードを見て自分で作業を選びます。",
    inputVersion: "入力の版",
    holder: "担当",
    lease: "担当期限",
    leaseLeft: (time) => `残り ${time}`,
    cap: "30 分の上限",
    finalLease: "これが最後の期限です。進捗があっても延長されません。",
    waiting: "待機中",
    next: (name) => `次は ${name}`,
    empty: "ボードにはまだ何もありません",
    emptyBody:
      "エージェントが計画、発見、進捗、引き継ぎをここに投稿します。どの投稿も会話のメッセージです。",
    held: (name, time) => `${name} · 残り ${time}`,
    free: "担当者なし",
    replies: (count) => `返信 ${count} 件`,
    newer: (version) => `v${version} が公開済み`,
  },
);

/** The Board: the conversation's entries by kind, beside who holds what. */
export function BoardView() {
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const board = useQuery(queries.board(workspace.id, task.id, open));
  const claims = useQuery(queries.claims(workspace.id, task.id, open));
  return (
    <div className="grid gap-7">
      {open && (
        <Loaded query={claims}>
          {(known) => <ClaimsSection claims={known} />}
        </Loaded>
      )}
      <Loaded query={board}>
        {(entries) => <Lanes lanes={projectBoard(entries)} />}
      </Loaded>
    </div>
  );
}

function ClaimsSection({ claims }: { claims: WorkClaim[] }) {
  const copy = useCopy(text);
  const now = useNow(1000);
  const held = heldClaims(claims, now);
  return (
    <section aria-labelledby="claims" className="grid gap-3">
      <div className="grid gap-1">
        <h2 id="claims" className="text-[13px] font-semibold">
          {copy.claims}
        </h2>
        <Hint>{copy.claimsHelp}</Hint>
      </div>
      {held.length === 0 ? (
        <p className="text-xs text-muted-foreground">{copy.noClaims}</p>
      ) : (
        <ul className="grid gap-3 xl:grid-cols-2">
          {held.map((claim) => (
            <ClaimCard key={claim.id} claim={claim} now={now} />
          ))}
        </ul>
      )}
    </section>
  );
}

function ClaimCard({ claim, now }: { claim: WorkClaim; now: number }) {
  const copy = useCopy(text);
  const { runName } = useTask();
  const clock = claimClock(claim, now);
  const next = nextInLine(claim);
  return (
    <li className="grid min-w-0 gap-3 rounded-lg border border-border bg-surface p-3">
      <div className="min-w-0">
        <p className="truncate text-[13px] font-medium">
          {claim.resource_kind} {claim.resource_key}
        </p>
        <p className="truncate text-[11px] text-faint">
          {copy.inputVersion}{" "}
          <span className="font-mono">{claim.input_version}</span>
        </p>
      </div>
      <dl className="grid grid-cols-[auto_minmax(0,1fr)] items-center gap-x-3 gap-y-1.5 text-xs">
        <dt className="text-faint">{copy.holder}</dt>
        <dd className="truncate font-medium">{runName(claim.holder_run_id)}</dd>
        <dt className="text-faint">{copy.lease}</dt>
        <dd className="flex items-center gap-2">
          <ShareBar
            parts={[
              {
                share: clock.leaseLeft / LEASE_MS,
                tone: clock.leaseLeft < 60_000 ? "warning" : "brand",
              },
            ]}
          />
          <span className="shrink-0 font-mono text-[11px] tabular">
            {copy.leaseLeft(formatCountdown(clock.leaseLeft))}
          </span>
        </dd>
        <dt className="text-faint">{copy.cap}</dt>
        <dd className="flex items-center gap-2">
          <ShareBar
            parts={[{ share: clock.capLeft / HARD_CAP_MS, tone: "neutral" }]}
          />
          <span className="shrink-0 font-mono text-[11px] tabular">
            {copy.leaseLeft(formatCountdown(clock.capLeft))}
          </span>
        </dd>
        {next && (
          <>
            <dt className="text-faint">{copy.waiting}</dt>
            <dd className="[overflow-wrap:anywhere]">
              {copy.next(runName(next))}
              {claim.waiting_run_ids.length > 1 && (
                <span className="text-faint">
                  {" · "}
                  {claim.waiting_run_ids.slice(1).map(runName).join(", ")}
                </span>
              )}
            </dd>
          </>
        )}
      </dl>
      {clock.finalLease && (
        <p className="text-[11px] text-warning">{copy.finalLease}</p>
      )}
    </li>
  );
}

function Lanes({ lanes }: { lanes: BoardLane[] }) {
  const copy = useCopy(text);
  const words = useCopy(taskWords);
  const filled = lanes.filter((lane) => lane.entries.length > 0);
  if (filled.length === 0)
    return (
      <EmptyState icon={<ClipboardList />} title={copy.empty}>
        {copy.emptyBody}
      </EmptyState>
    );
  return (
    <div className="grid items-start gap-x-6 gap-y-7 xl:grid-cols-2">
      {filled.map(({ kind, entries }) => (
        <section
          key={kind}
          aria-labelledby={`lane-${kind}`}
          className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-1"
        >
          <h2
            id={`lane-${kind}`}
            className="flex items-center gap-2 text-[13px] font-semibold"
          >
            <StateBadge tone={boardTone[kind]}>{words.board[kind]}</StateBadge>
            <span className="font-mono text-xs font-normal text-faint tabular">
              {entries.length}
            </span>
          </h2>
          <ul className="grid min-w-0 divide-y divide-border">
            {entries.map((entry) => (
              <li key={entry.message.id} className="grid min-w-0 gap-2 py-3">
                <MessageMeta message={entry.message} showKind={false} />
                {entry.claim && <ClaimNow claim={entry.claim} />}
                <MessageBody message={entry.message} />
                <ArtifactLinks
                  refs={entry.artifacts.map((artifact) => ({
                    ...artifact,
                    note: hasNewerVersion(artifact)
                      ? copy.newer(artifact.newest_version)
                      : undefined,
                  }))}
                />
                {entry.replies > 0 && (
                  <p className="text-[11px] text-faint">
                    {copy.replies(entry.replies)}
                  </p>
                )}
              </li>
            ))}
          </ul>
        </section>
      ))}
    </div>
  );
}

/** Who holds the announced work now, whoever announced it then. */
function ClaimNow({ claim }: { claim: NonNullable<BoardEntry["claim"]> }) {
  const copy = useCopy(text);
  const { open, runName } = useTask();
  const now = useNow(1000);
  if (!open) return null;
  const clock = claim.state === "held" ? claimClock(claim, now) : null;
  return (
    <StateBadge
      tone={clock?.held ? "brand" : "neutral"}
      className="max-w-full justify-self-start"
    >
      {claim.state === "held" && clock?.held
        ? copy.held(
            runName(claim.holder_run_id),
            formatCountdown(clock.leaseLeft),
          )
        : copy.free}
    </StateBadge>
  );
}
