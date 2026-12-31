import type {
  Message,
  PeerWaitCondition,
  PeerWaitRegistration,
} from "../api/types";
import { Badge } from "../components/ui/badge";
import { formatDateTime } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { useTask } from "./context";
import { taskWords } from "./copy";
import { Some } from "./graph/details-parts";
import { OriginalMessage, useAuthorName } from "./message";
import type { NoticeRecord } from "./notices";

const copy = localized(
  {
    any: "Any of the following",
    reply: "Reply to message",
    artifact: "Artifact",
    from: "Message from",
    mention: "A direct mention",
    claim: "Release or expiry of Work Claim",
    elapsed: (seconds: number) => `After ${seconds} seconds`,
    deadline: "Deadline",
    impossible: {
      missing_message: "Message unavailable",
      run_unavailable: "Run unavailable",
      artifact_withdrawn: "Artifact withdrawn",
      claim_unavailable: "Claim unavailable",
      no_other_participant: "No other Participant",
    },
    messages: "Directed messages",
  },
  {
    any: "待機条件（いずれか）",
    reply: "メッセージへの返信",
    artifact: "成果物",
    from: "メッセージの送信元",
    mention: "自分宛てのメンション",
    claim: "作業ロックの解放または期限切れ",
    elapsed: (seconds) => `${seconds} 秒経過`,
    deadline: "期限",
    impossible: {
      missing_message: "メッセージを参照できません",
      run_unavailable: "Run は参加していません",
      artifact_withdrawn: "成果物は取り下げられました",
      claim_unavailable: "作業ロックは無効です",
      no_other_participant: "他の参加者がいません",
    },
    messages: "宛先付きメッセージ",
  },
);

// Compare full IDs and versions, even if two labels abbreviate to the same text.
const conditionKey = (condition: PeerWaitCondition) =>
  JSON.stringify(condition, Object.keys(condition).sort());

export const useDependency = () => {
  const words = useCopy(copy);
  const { locale } = useI18n();
  const { runName } = useTask();
  const describe = (condition: PeerWaitCondition) => {
    switch (condition.kind) {
      case "mention":
        return words.mention;
      case "reply":
        return `${words.reply} · ${condition.message_id.slice(-8)}`;
      case "message_from":
        return `${words.from} ${runName(condition.run_id)} · ${condition.run_id.slice(-8)}`;
      case "elapsed":
        return words.elapsed(condition.seconds);
      case "artifact":
        return `${words.artifact} ${condition.artifact_id.slice(-8)} ≥ v${condition.minimum_version}`;
      case "claim_released":
        return `${words.claim} ${condition.claim_id.slice(-8)}${condition.claim_generation == null ? "" : " #" + condition.claim_generation}`;
    }
  };
  return (wait: PeerWaitRegistration) => {
    const impossible = new Map(
      wait.impossible.map((item) => [
        conditionKey(item.condition),
        words.impossible[item.reason],
      ]),
    );
    const conditions = wait.any_of.map((condition) => {
      const name = describe(condition);
      const reason = impossible.get(conditionKey(condition));
      return { condition, name: reason ? `${name} (${reason})` : name, reason };
    });
    return {
      conditions,
      deadline: `${words.deadline} · ${formatDateTime(wait.deadline_at, locale)}`,
    };
  };
};

export const PeerDependencies = ({ wait }: { wait: PeerWaitRegistration }) => {
  const words = useCopy(copy);
  const { conditions, deadline } = useDependency()(wait);
  return (
    <div className="grid min-w-0 gap-1 text-xs [overflow-wrap:anywhere]">
      <span className="font-medium">{words.any}</span>
      <ul className="grid gap-1 text-muted-foreground">
        {conditions.map(({ condition, name, reason }, index) => (
          <li key={index} className={reason ? "text-warning" : ""}>
            {name}{" "}
            {condition.kind === "reply" && !reason && (
              <OriginalMessage id={condition.message_id} />
            )}
          </li>
        ))}
      </ul>
      <time dateTime={wait.deadline_at}>{deadline}</time>
    </div>
  );
};

export const NoticeRow = ({ notice }: { notice: NoticeRecord }) => {
  const words = useCopy(taskWords);
  const { locale } = useI18n();
  const { runName } = useTask();
  const { priority, delivery_state, message_id, presented_at, interrupted_at } =
    notice;
  const when = (stamp: string) => (
    <time dateTime={stamp} className="font-mono text-[11px] text-faint">
      {formatDateTime(stamp, locale)}
    </time>
  );
  return (
    <div className="grid min-w-0 gap-1 text-xs [overflow-wrap:anywhere]">
      <div className="flex flex-wrap items-center gap-1">
        <span title={notice.run_id}>
          @{runName(notice.run_id)} · {notice.run_id.slice(-8)}
        </span>
        {priority && (
          <Badge tone={priority === "urgent" ? "danger" : "neutral"}>
            {words.priority[priority]}
          </Badge>
        )}
        <Badge tone={delivery_state === "presented" ? "success" : "warning"}>
          {words.delivery[delivery_state]}
        </Badge>
        {when(
          delivery_state === "presented" && presented_at
            ? presented_at
            : notice.created_at,
        )}
      </div>
      {interrupted_at && (
        <span className="text-warning">
          {words.interrupted} {when(interrupted_at)}
        </span>
      )}
      {presented_at && delivery_state === "downgraded" && (
        <span>
          {words.delivery.presented} {when(presented_at)}
        </span>
      )}
      {message_id && <OriginalMessage id={message_id} />}
    </div>
  );
};

export const NoticeRows = ({ notices }: { notices: NoticeRecord[] }) => {
  const words = useCopy(taskWords);
  if (!notices.length) return null;
  return (
    <section
      aria-label={words.notices}
      className="relative z-10 grid min-w-0 gap-1"
    >
      <h5 className="text-xs font-semibold">
        {words.notices} · {notices.length}
      </h5>
      <Some items={[...notices].reverse()}>
        {(notice) => (
          <li key={notice.id} className="py-1.5">
            <NoticeRow notice={notice} />
          </li>
        )}
      </Some>
    </section>
  );
};

export type DirectedMessage = { message: Message; to: string };

export const DirectedMessages = ({
  entries,
}: {
  entries: DirectedMessage[];
}) => {
  const words = useCopy(taskWords);
  const { messages } = useCopy(copy);
  const { runName } = useTask();
  const author = useAuthorName();
  if (!entries.length) return null;
  return (
    <section aria-label={messages}>
      <h5 className="font-semibold">{messages}</h5>
      <Some items={[...entries].reverse()}>
        {({ message, to }) => (
          <li
            key={message.id + to}
            className="grid gap-1 py-1.5 [overflow-wrap:anywhere]"
          >
            <span>
              {author(message)} → {runName(to)} · {to.slice(-8)}
            </span>
            {message.priority && (
              <span>{words.priority[message.priority]}</span>
            )}
            <OriginalMessage id={message.id} />
          </li>
        )}
      </Some>
    </section>
  );
};
