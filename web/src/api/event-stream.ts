/** One event of a `text/event-stream` body. */
export type StreamEvent = {
  /** Where to go on from after the stream breaks off. */
  id: string | null;
  event: string;
  data: string;
};

/** Takes the text of a stream piece by piece and returns the finished events. */
export const eventParser = (): ((text: string) => StreamEvent[]) => {
  let rest = "";
  let id: string | null = null;
  let event = "";
  let data: string[] = [];
  return (text) => {
    rest += text;
    const events: StreamEvent[] = [];
    for (;;) {
      const end = /\r\n|\n|\r/.exec(rest);
      // A lone CR at the very end can be the first half of a CRLF.
      if (!end || (end[0] === "\r" && end.index === rest.length - 1)) break;
      const line = rest.slice(0, end.index);
      rest = rest.slice(end.index + end[0].length);
      if (line === "") {
        if (data.length > 0)
          events.push({ id, event: event || "message", data: data.join("\n") });
        event = "";
        data = [];
        continue;
      }
      // A line that starts with a colon only keeps the connection open.
      const [, field = "", value = ""] =
        /^([^:]*)(?:: ?(.*))?$/s.exec(line) ?? [];
      if (field === "data") data.push(value);
      else if (field === "event") event = value;
      else if (field === "id" && !value.includes("\0")) id = value;
    }
    return events;
  };
};

export const isEventStream = (response: Response): boolean => {
  return (
    response.headers
      .get("content-type")
      ?.toLowerCase()
      .startsWith("text/event-stream") ?? false
  );
};

/** The events of a response as they arrive, until the server ends it. */
export const readEvents = async function* (
  response: Response,
): AsyncGenerator<StreamEvent> {
  if (!response.body) return;
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  const parse = eventParser();
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return;
      yield* parse(decoder.decode(value, { stream: true }));
    }
  } finally {
    // Leaving the loop early closes the connection.
    await reader.cancel().catch(() => {});
  }
};
