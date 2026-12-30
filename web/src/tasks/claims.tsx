import { useQuery } from "@tanstack/react-query";
import { queries } from "../api/queries";
import type { BoardEntry, WorkClaim } from "../api/types";
import { Loaded } from "../components/form";
import { Disclosure, Hint, StateBadge } from "../components/patterns";
import { ShareBar } from "../components/share-bar";
import { formatCountdown } from "../format";
import { localized, useCopy } from "../ui";
import { useNow } from "../use-now";
import { useWorkspace } from "../workspaces/context";
import {
  claimClock,
  HARD_CAP_MS,
  heldClaims,
  LEASE_MS,
  nextInLine,
} from "./claims-model";
import { useTask } from "./context";
import { RunName } from "./run-name";

const text = localized(
  {
    claims: (count: number) => `Exclusive work in progress (${count})`,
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
    held: (name: string, time: string) => `${name}, ${time} left`,
    free: "Free to take",
  },
  {
    claims: (count) => `担当中の作業（${count}）`,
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
    held: (name, time) => `${name}（残り ${time}）`,
    free: "担当者なし",
  },
);

/** The work that one Agent alone does now, for as long as its lease lasts. */
export function HeldClaims() {
  const copy = useCopy(text);
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const claims = useQuery(queries.claims(workspace.id, task.id, open));
  const now = useNow(1000);
  return (
    <Loaded query={claims}>
      {(known) => {
        const held = heldClaims(known, now);
        return (
          <Disclosure summary={copy.claims(held.length)}>
            <Hint>{held.length > 0 ? copy.claimsHelp : copy.noClaims}</Hint>
            {held.length > 0 && (
              <ul className="grid max-h-72 min-w-0 gap-3 overflow-y-auto @3xl/main:grid-cols-2">
                {held.map((claim) => (
                  <ClaimCard key={claim.id} claim={claim} now={now} />
                ))}
              </ul>
            )}
          </Disclosure>
        );
      }}
    </Loaded>
  );
}

function ClaimCard({ claim, now }: { claim: WorkClaim; now: number }) {
  const copy = useCopy(text);
  const { runName } = useTask();
  const clock = claimClock(claim, now);
  const next = nextInLine(claim);
  return (
    <li className="grid min-w-0 content-start gap-3 rounded-lg border border-border bg-surface p-3">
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
        <dd className="min-w-0 font-medium">
          <RunName id={claim.holder_run_id} />
        </dd>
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
                  {" "}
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

/** Who holds the announced work now, whoever announced it then. */
export function ClaimNow({
  claim,
}: {
  claim: NonNullable<BoardEntry["claim"]>;
}) {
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
