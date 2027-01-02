import { useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useMemo, useState } from "react";
import { api } from "../../api/client";
import { queries } from "../../api/queries";
import { useWorkspace } from "../../workspaces/context";
import { mergeNotices } from "../notices";
import { useTask } from "../context";
import {
  asksToRead,
  follow,
  keepNews,
  newsOf,
  nothingFresh,
  withNews,
  type News,
} from "./feed";
import type { Records } from "./story";

/** News that arrive this close together are drawn at once. */
const BATCH_MS = 250;
/** The timeline is read again at most this often, and less if reading is slow. */
const REREAD_MS = 1_500;

/** The records of the open Task, kept fresh for as long as it goes on. */
export const useFeed = () => {
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const { task, open } = useTask();
  const [streaming, setStreaming] = useState(true);
  const [fresh, setFresh] = useState(nothingFresh);
  const timeline = useQuery(
    queries.timeline(
      workspace.id,
      task.id,
      open ? (streaming ? "slowly" : "often") : false,
    ),
  );
  const approvals = useQuery(queries.approvals(workspace.id)).data;

  useEffect(() => {
    if (!open) return;
    const stop = new AbortController();
    const { signal } = stop;
    const { queryKey } = queries.timeline(workspace.id, task.id, false);
    let waiting: News[] = [];
    let drawing: ReturnType<typeof setTimeout> | undefined;
    let reading: ReturnType<typeof setTimeout> | undefined;
    let took = 0;
    const readAgain = async () => {
      const start = Date.now();
      await Promise.all([
        client.invalidateQueries({ queryKey }),
        client.invalidateQueries(queries.task(workspace.id, task.id)),
      ]);
      took = Date.now() - start;
      reading = undefined;
    };
    const draw = () => {
      const news = waiting;
      waiting = [];
      drawing = undefined;
      const read = client.getQueryData(queryKey);
      setFresh((known) => keepNews(known, news, read));
      if (news.some(asksToRead))
        reading ??= setTimeout(
          () => void readAgain(),
          Math.max(REREAD_MS, 4 * took),
        );
    };
    void follow({
      connect: (cursor) =>
        api.tasks.events(workspace.id, task.id, cursor, { signal }),
      hear: (event) => {
        const news = newsOf(event);
        if (!news) return;
        waiting.push(news);
        drawing ??= setTimeout(draw, BATCH_MS);
      },
      connected: setStreaming,
      signal,
    });
    return () => {
      stop.abort();
      clearTimeout(drawing);
      clearTimeout(reading);
    };
  }, [client, open, workspace.id, task.id]);

  const { data } = timeline;
  const records = useMemo((): Records | undefined => {
    if (!data) return undefined;
    const timeline = withNews(data, fresh);
    const current =
      Date.parse(task.updated_at) > Date.parse(data.task.updated_at)
        ? task
        : data.task;
    return {
      ...timeline,
      task: current,
      notices: mergeNotices(data.task.notices, task.notices, timeline.notices),
      approvals: approvals ?? [],
    };
  }, [data, fresh, approvals, task]);
  return { timeline, records, streaming };
};
