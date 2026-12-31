import type {
  NoticePriority,
  RunActivityItem,
  TaskNoticeItem,
  TaskTimeline,
} from "../api/types.ts";
import { isJsonObject } from "../json.ts";

const isPriority = (value: unknown): value is NoticePriority =>
  value === "normal" || value === "high" || value === "urgent";
const timestamp = (value: unknown): value is string =>
  typeof value === "string" && Number.isFinite(Date.parse(value));

export const isNotice = (value: unknown): value is TaskNoticeItem =>
  isJsonObject(value) &&
  typeof value.id === "string" &&
  typeof value.run_id === "string" &&
  (value.message_id === null || typeof value.message_id === "string") &&
  typeof value.kind === "string" &&
  isPriority(value.priority) &&
  (value.reason == null || typeof value.reason === "string") &&
  (value.delivery_state === "pending" ||
    value.delivery_state === "presented" ||
    value.delivery_state === "downgraded") &&
  timestamp(value.created_at) &&
  (value.presented_at === null || timestamp(value.presented_at)) &&
  (value.interrupted_at == null || timestamp(value.interrupted_at));

/** Older activity rows only identify the Notice and Message. */
export type NoticeRecord = Omit<TaskNoticeItem, "priority"> & {
  priority: NoticePriority | null;
};

/** Redelivered snapshots cannot undo a downgrade, interruption or presentation. */
export const mergeNotices = (
  ...sources: (TaskNoticeItem[] | undefined)[]
): TaskNoticeItem[] => {
  const byId = new Map<string, TaskNoticeItem>();
  for (const rows of sources)
    for (const row of rows ?? []) {
      const old = byId.get(row.id);
      if (!old) {
        byId.set(row.id, row);
        continue;
      }
      const downgraded =
        old.delivery_state === "downgraded" ||
        row.delivery_state === "downgraded";
      const presented_at = old.presented_at ?? row.presented_at;
      byId.set(row.id, {
        ...row,
        priority:
          old.delivery_state === "downgraded" ? old.priority : row.priority,
        delivery_state: downgraded
          ? "downgraded"
          : presented_at || old.delivery_state === "presented"
            ? "presented"
            : row.delivery_state,
        presented_at,
        interrupted_at: old.interrupted_at ?? row.interrupted_at,
      });
    }
  return [...byId.values()];
};

const delivered = (row: RunActivityItem, old?: NoticeRecord): NoticeRecord => {
  const { payload, started_at } = row;
  const state = payload.delivery_state ?? row.status;
  const interrupted = timestamp(payload.interrupted_at)
    ? payload.interrupted_at
    : null;
  const presented = timestamp(payload.presented_at)
    ? payload.presented_at
    : state === "pending" || payload.presented_at === null
      ? null
      : started_at;
  return {
    id: typeof payload.notice_id === "string" ? payload.notice_id : row.id,
    run_id: row.run_id,
    kind: old?.kind ?? row.label,
    reason:
      old?.reason ??
      (typeof payload.reason === "string" ? payload.reason : null),
    message_id:
      old?.message_id ??
      (typeof payload.message_id === "string" ? payload.message_id : null),
    priority: isPriority(payload.priority)
      ? payload.priority
      : (old?.priority ?? null),
    created_at:
      old?.created_at ??
      (timestamp(payload.created_at) ? payload.created_at : started_at),
    delivery_state:
      old?.delivery_state === "downgraded" || state === "downgraded"
        ? "downgraded"
        : old?.presented_at || presented
          ? "presented"
          : "pending",
    presented_at: old?.presented_at ?? presented,
    interrupted_at: old?.interrupted_at ?? interrupted,
  };
};

/** Both views use the same history even while activity arrives ahead of a refresh. */
export const noticesOf = ({
  task,
  notices,
  activities,
}: Pick<TaskTimeline, "task" | "notices" | "activities">): NoticeRecord[] => {
  const rows = new Map<string, NoticeRecord>(
    mergeNotices(task.notices, notices).map((row) => [row.id, row]),
  );
  for (const activity of activities) {
    if (activity.activity_kind !== "notice_delivered") continue;
    const id = activity.payload.notice_id;
    const record = delivered(
      activity,
      typeof id === "string" ? rows.get(id) : undefined,
    );
    rows.set(record.id, record);
  }
  return [...rows.values()].sort(
    (a, b) => Date.parse(a.created_at) - Date.parse(b.created_at),
  );
};

/** A future presentation or interruption is invisible in an earlier frame. */
export const noticeAt = (notice: NoticeRecord, at: number): NoticeRecord => {
  const presented_at =
    notice.presented_at && Date.parse(notice.presented_at) <= at
      ? notice.presented_at
      : null;
  return {
    ...notice,
    delivery_state:
      notice.delivery_state === "presented" &&
      notice.presented_at &&
      !presented_at
        ? "pending"
        : notice.delivery_state,
    presented_at,
    interrupted_at:
      notice.interrupted_at && Date.parse(notice.interrupted_at) <= at
        ? notice.interrupted_at
        : null,
  };
};
