import type {
  GoalRevision,
  Message,
  NewMessage,
  TaskDetail,
} from "../api/types.ts";

/**
 * Whom a Message should reach. Runs hear of Board entries at their next turn;
 * a Run that is named or answered gets a notice of its own. Anything else
 * stays in the history until somebody looks.
 */
export type Audience =
  | { to: "everyone" }
  | { to: "question" }
  | { to: "run"; run: string }
  | { to: "author"; message: string };
export function composeMessage(text: string, audience: Audience): NewMessage {
  const body = text.trim();
  switch (audience.to) {
    case "everyone":
      return { body, board_kind: "announcement" };
    case "question":
      return { body, board_kind: "question" };
    case "run":
      return { body: `@${audience.run} ${body}` };
    case "author":
      return { body, reply_to_id: audience.message };
  }
}

/** Writes `@<id>` as the name of the Run or person it stands for. */
export function showMentions(
  body: string,
  nameOf: (id: string) => string | null,
): string {
  return body.replace(
    /@([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12})/gi,
    (mention, id: string) => {
      const name = nameOf(id.toLowerCase());
      return name === null ? mention : `@${name}`;
    },
  );
}

/**
 * The request that began the Task, unless the conversation already carries it.
 * A Goal revision and the Message about it share their time.
 */
export function unpostedRequest(
  task: TaskDetail,
  messages: Message[],
): GoalRevision | null {
  const request = task.goals.find((goal) => goal.revision === 1);
  return request &&
    !messages.some(
      (message) =>
        message.board_kind === "goal_revised" &&
        message.created_at === request.created_at,
    )
    ? request
    : null;
}
