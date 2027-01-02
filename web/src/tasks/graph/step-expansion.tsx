import { useQuery } from "@tanstack/react-query";
import { useMemo, useState, type ReactNode } from "react";
import { queries } from "../../api/queries";
import type { JsonObject, RunActivityDetail } from "../../api/types";
import { Loaded } from "../../components/form";
import { Disclosure, Hint, Notice, Pre } from "../../components/patterns";
import { prettyJson } from "../../json";
import { cn } from "../../lib/utils";
import { useCopy } from "../../ui";
import { useWorkspace } from "../../workspaces/context";
import { patchLines, type PatchLine } from "./patch";
import { detailsCopy } from "./details-copy";
import type { Sentence } from "./sentences";
import { factsOf, opensUp, payloadOf } from "./step-facts";
import type { Step } from "./turns";

type StepProps = { step: Step; task: string };

/** What a step did in one line; what it got and gave back only on a click. */
export const StepSummary = ({
  sentence: { text, weight, failed },
  ...props
}: StepProps & { sentence: Sentence }) => {
  const [open, setOpen] = useState(false);
  // What went wrong has to stand out, and mere looking has to step back.
  const ink = failed
    ? "text-destructive"
    : weight === "context"
      ? "text-muted-foreground"
      : "text-foreground";
  if (!opensUp(props.step))
    return <p className={cn("[overflow-wrap:anywhere]", ink)}>{text}</p>;
  return (
    <Disclosure
      onToggle={({ currentTarget }) => setOpen(currentTarget.open)}
      summary={
        <span className={cn(ink, !open && !failed && "line-clamp-2")}>
          {text}
        </span>
      }
    >
      {open && <StepExpansion {...props} />}
    </Disclosure>
  );
};

/**
 * Mounted only while a person has the step open, so this is the place to ask
 * the server for contents that the timeline does not carry.
 */
const StepExpansion = ({ step, task }: StepProps) => {
  const copy = useCopy(detailsCopy);
  if (factsOf(step).hasContent)
    return <StoredContent activity={step.id} task={task} />;
  const { input, output } = payloadOf(step);
  return (
    <>
      {input && <Part title={copy.toolInput}>{written(input)}</Part>}
      {output && <Part title={copy.toolOutput}>{written(output)}</Part>}
    </>
  );
};

const StoredContent = ({
  activity,
  task,
}: {
  activity: string;
  task: string;
}) => {
  const { workspace } = useWorkspace();
  const detail = useQuery(queries.activityDetail(workspace.id, task, activity));
  return (
    <Loaded query={detail}>{(found) => <Content detail={found} />}</Loaded>
  );
};

const Content = ({ detail }: { detail: RunActivityDetail }) => {
  const copy = useCopy(detailsCopy);
  switch (detail.state) {
    case "available":
      return (
        <>
          {detail.input_text !== null && (
            <Part title={copy.toolInput} cut={detail.input_truncated}>
              {detail.input_text}
            </Part>
          )}
          {detail.diff_text !== null && (
            <Part title={copy.toolDiff} cut={detail.diff_truncated}>
              <Patch text={detail.diff_text} />
            </Part>
          )}
          {detail.output_text !== null && (
            <Part title={copy.toolOutput} cut={detail.output_truncated}>
              {detail.output_text}
            </Part>
          )}
        </>
      );
    case "empty":
      return <Hint>{copy.contentEmpty}</Hint>;
    case "expired":
      return <Notice>{copy.contentExpired}</Notice>;
    case "withdrawn":
      return <Notice tone="warning">{copy.contentWithdrawn}</Notice>;
  }
};

const Part = ({
  title,
  cut = false,
  children,
}: {
  title: string;
  /** Whether the middle was left out. */
  cut?: boolean;
  children: ReactNode;
}) => {
  const copy = useCopy(detailsCopy);
  return (
    <div className="grid min-w-0 gap-1">
      <span className="flex flex-wrap gap-x-2 text-[11px] text-faint">
        <span>{title}</span>
        {cut && <span className="text-warning">{copy.cut}</span>}
      </span>
      <Pre>{children}</Pre>
    </div>
  );
};

const lineLook: Record<PatchLine["kind"], string> = {
  added: "bg-success-soft text-foreground",
  removed: "bg-destructive-soft text-foreground",
  place: "text-faint",
  same: "",
};
/** A diff whose signs stay, so that no line is told by its colour alone. */
const Patch = ({ text }: { text: string }) => {
  const lines = useMemo(() => patchLines(text), [text]);
  return lines.map(({ kind, text }, index) => (
    <span
      key={index}
      data-line={kind}
      className={cn("-mx-2.5 block px-2.5", lineLook[kind])}
    >
      {text || " "}
    </span>
  ));
};

/** A lone command or its output reads best as it was written. */
const written = (value: JsonObject): string => {
  const [only, ...others] = Object.values(value);
  return typeof only === "string" && others.length === 0
    ? only
    : prettyJson(value);
};
