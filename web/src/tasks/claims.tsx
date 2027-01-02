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
    claims: (count: number) => `Active Work Claims (${count})`,
    claimsHelp:
      "At most one Run holds an exclusive lease per resource. Leases run 5 minutes, renew only on verifiable progress, and expire unconditionally at 30 minutes.",
    noClaims:
      "No active Work Claims right now. Participants coordinate freely via the Board.",
    inputVersion: "Input revision",
    holder: "Holder",
    lease: "Lease window",
    leaseLeft: (time: string) => `${time} left`,
    cap: "30-min hard cap",
    finalLease: "Final window — cannot be renewed past the 30-minute hard cap.",
    waiting: "Queued",
    next: (name: string) => `Next: ${name}`,
    held: (name: string, time: string) => `${name} (${time} left)`,
    free: "Available",
  },
  {
    claims: (count) => `アクティブな作業ロック（${count}）`,
    claimsHelp:
      "1 つのリソースに対して排他リースを保持できるのは 1 Run のみです。リースは 5 分間で、検証可能な進捗がある場合のみ延長でき、最大 30 分で強制終了します。",
    noClaims:
      "現在ロック中の作業はありません。参加者はボードを確認して自由に作業を選びます。",
    inputVersion: "入力バージョン",
    holder: "保持中",
    lease: "リース残時間",
    leaseLeft: (time) => `残り ${time}`,
    cap: "30 分最大上限",
    finalLease: "最終リース期間です（30 分の上限を超える延長はできません）。",
    waiting: "待機キュー",
    next: (name) => `次の候補: ${name}`,
    held: (name, time) => `${name}（残り ${time}）`,
    free: "取得可能",
  },
);

/** The work that one Agent alone does now, for as long as its lease lasts. */
export const HeldClaims = () => {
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
};

const ClaimCard = ({ claim, now }: { claim: WorkClaim; now: number }) => {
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
};

/** Who holds the announced work now, whoever announced it then. */
export const ClaimNow = ({
  claim,
}: {
  claim: NonNullable<BoardEntry["claim"]>;
}) => {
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
};
