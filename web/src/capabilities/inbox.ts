import { useCompletionReviews } from "../collaboration/completion-review";
import { useQuery } from "@tanstack/react-query";
import { apiFetch } from "../transport";
import type { ApprovalCard } from "../generated/models";

/** Every page of one filtered approvals list; an inbox must not stop at page one. */
export async function every(path: string, signal: AbortSignal) {
  const items: ApprovalCard[] = [];
  let cursor: string | null = null;
  do {
    const page: { items: ApprovalCard[]; next_cursor: string | null } =
      await apiFetch(
        `${path}${cursor ? `&cursor=${encodeURIComponent(cursor)}` : ""}`,
        { signal },
      );
    items.push(...page.items);
    cursor = page.next_cursor;
  } while (cursor);
  return items;
}

/**
 * The signed-in approver's inbox: capability approvals they may decide and
 * the unexpired Run grants they may revoke. An Eligible approver may
 * be unable to read the Thread, so decisions and revocations live here.
 * Keys start with `core-approvals`, so every decision refreshes them.
 */
export function usePendingApprovalInbox(enabled: boolean) {
  return useQuery({
    queryKey: ["core-approvals", "inbox", "pending"],
    queryFn: ({ signal }) =>
      every("/api/capabilities/approvals?state=pending&role=approver", signal),
    refetchInterval: enabled ? 5000 : false,
    retry: false,
    enabled,
  });
}

export function useApprovalInbox(enabled: boolean) {
  const reviews = useCompletionReviews(enabled);
  const pending = usePendingApprovalInbox(enabled);
  const grants = useQuery({
    queryKey: ["core-approvals", "inbox", "grants"],
    queryFn: ({ signal }) =>
      every("/api/capabilities/approvals?state=active&role=approver", signal),
    refetchInterval: 5000,
    retry: false,
    enabled,
  });
  // The server already filters; the same rule here keeps the inbox exact.
  return {
    reviews: enabled && !reviews.isError ? reviews.data : undefined,
    pending: pending.data?.filter(
      (item) => item.state === "pending" && item.viewer_is_approver,
    ),
    grants: grants.data?.filter(
      (item) =>
        item.kind === "grant" &&
        item.state === "active" &&
        item.viewer_is_approver,
    ),
  };
}
