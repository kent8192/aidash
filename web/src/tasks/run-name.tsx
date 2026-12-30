import { EngineMark, useEngineName } from "../agents/engine-mark";
import { cn } from "../lib/utils";
import { useTask } from "./context";

/** A Run by its name, with the mark of the engine that does its work. */
export function RunName({ id, className }: { id: string; className?: string }) {
  const { runName, engineOf } = useTask();
  const engineName = useEngineName();
  const engine = engineOf(id);
  return (
    <span
      className={cn(
        "inline-flex min-w-0 max-w-full items-center gap-1.5",
        className,
      )}
    >
      {engine && (
        <span title={engineName(engine.kind)} className="shrink-0">
          <EngineMark
            kind={engine.kind}
            provider={engine.provider}
            className="size-3.5"
          />
        </span>
      )}
      <span className="min-w-0 truncate">{runName(id)}</span>
    </span>
  );
}
