import { useState } from "react";
import { Disclosure, Pre } from "../../components/patterns";
import type { JsonObject } from "../../api/types";
import { prettyJson } from "../../json";
import { cn } from "../../lib/utils";
import { useCopy } from "../../ui";
import { detailsCopy } from "./details-copy";
import { payloadOf } from "./thread";
import type { Step } from "./turns";

/** What a step did in one line; what it got and gave back only on a click. */
export function StepSummary({
  step,
  sentence,
}: {
  step: Step;
  sentence: string;
}) {
  const [open, setOpen] = useState(false);
  if (!canExpand(step))
    return <p className="[overflow-wrap:anywhere]">{sentence}</p>;
  return (
    <Disclosure
      onToggle={({ currentTarget }) => setOpen(currentTarget.open)}
      summary={
        <span className={cn("text-foreground", !open && "line-clamp-1")}>
          {sentence}
        </span>
      }
    >
      {open && <StepExpansion step={step} />}
    </Disclosure>
  );
}

/** Whether there is anything to see behind the line. */
function canExpand(step: Step): boolean {
  const { input, output } = payloadOf(step);
  return input !== null || output !== null;
}

/**
 * Mounted only while a person has the step open, so this is the place to ask
 * the server for contents that the timeline does not carry.
 */
function StepExpansion({ step }: { step: Step }) {
  const copy = useCopy(detailsCopy);
  const { input, output } = payloadOf(step);
  return (
    <>
      {input && <Content title={copy.toolInput} value={input} />}
      {output && <Content title={copy.toolOutput} value={output} />}
    </>
  );
}

function Content({ title, value }: { title: string; value: JsonObject }) {
  const [only, ...others] = Object.values(value);
  return (
    <div className="grid min-w-0 gap-1">
      <span className="text-[11px] text-faint">{title}</span>
      <Pre>
        {/* A lone command or its output reads best as it was written. */}
        {typeof only === "string" && others.length === 0
          ? only
          : prettyJson(value)}
      </Pre>
    </div>
  );
}
