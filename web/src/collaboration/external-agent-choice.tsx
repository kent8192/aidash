import { humanAnswer } from "../generated/aidash";
import type { HumanRequest } from "../types";
import type { Submit } from "../forms";
import { Badge, useI18n } from "../ui";
import { Hint } from "../components/patterns";
import { Button } from "../components/ui/button";
import {
  externalAgentChoiceKey,
  type ExternalAgentChoicePrompt,
} from "./external-agent-choice-model";

/** One button per choice, each with what it does. */
export function ExternalAgentChoice({
  request,
  prompt,
  submit,
}: {
  request: HumanRequest;
  prompt: ExternalAgentChoicePrompt;
  submit: Submit;
}) {
  const { t } = useI18n();
  return (
    <div className="grid min-w-0 justify-items-start gap-3">
      <Badge value={request.kind} />
      <p className="text-[13px] leading-relaxed text-foreground">
        {t(`${prompt.kind}_question`)}
      </p>
      {(prompt.harness || prompt.detail) && (
        <Hint>
          {[prompt.harness, prompt.detail].filter(Boolean).join(": ")}
        </Hint>
      )}
      <ul className="grid w-full gap-2">
        {prompt.choices.map((choice) => {
          const key = externalAgentChoiceKey(prompt.kind, choice);
          return (
            <li key={choice} className="grid justify-items-start gap-1">
              <Button
                type="button"
                variant="outline"
                aria-describedby={`${request.id}-${choice}`}
                onClick={() =>
                  void submit(() => humanAnswer(request.id, choice))
                }
              >
                {t(key)}
              </Button>
              <span
                id={`${request.id}-${choice}`}
                className="text-xs text-muted-foreground"
              >
                {t(`${key}_effect`)}
              </span>
            </li>
          );
        })}
      </ul>
    </div>
  );
}
