import type { WorkClaim } from "../api/types.ts";

/** A lease lasts five minutes, and renewals end 30 minutes after the grant. */
export const LEASE_MS = 5 * 60_000;
export const HARD_CAP_MS = 30 * 60_000;

/** What a claim and its entry on the Board both say about its times. */
type Lease = Pick<WorkClaim, "expires_at" | "hard_cap_at"> &
  Partial<Pick<WorkClaim, "released_at">>;
type ClaimClock = {
  /** False from the instant of expiry: anyone may take the work then. */
  held: boolean;
  leaseLeft: number;
  capLeft: number;
  /** Progress cannot extend this lease, because it ends at the hard cap. */
  finalLease: boolean;
};
export const claimClock = (lease: Lease, now: number): ClaimClock => {
  const cap = Date.parse(lease.hard_cap_at);
  const expiry = Math.min(Date.parse(lease.expires_at), cap);
  const held = !lease.released_at && now < expiry;
  // The server's clock decides. A slow device would show longer times than exist.
  return {
    held,
    leaseLeft: held ? Math.min(expiry - now, LEASE_MS) : 0,
    capLeft: held ? Math.min(cap - now, HARD_CAP_MS) : 0,
    finalLease: expiry >= cap,
  };
};
/**
 * Who is first in line at expiry. A waiting peer goes before the former
 * holder, who may take the work again only when nobody waits.
 */
export const nextInLine = (claim: WorkClaim): string | null => {
  return claim.waiting_run_ids[0] ?? null;
};
/** Claims somebody holds now, the one that lapses first at the top. */
export const heldClaims = (claims: WorkClaim[], now: number): WorkClaim[] => {
  return claims
    .filter((claim) => claimClock(claim, now).held)
    .sort((left, right) => left.expires_at.localeCompare(right.expires_at));
};
