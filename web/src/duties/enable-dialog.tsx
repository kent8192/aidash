import { useMutation, useQueryClient } from "@tanstack/react-query";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { Duty } from "../api/types";
import { FormFooter, onSubmit } from "../components/form";
import { Facts, formClass, Hint, Pre, Section } from "../components/patterns";
import { formatCredits } from "../format";
import { localized, Modal, useCopy, useI18n } from "../ui";
import { useWorkspace } from "../workspaces/context";
import { dutyWords } from "./copy";
import { DutyFacts } from "./duty-facts";

const text = localized(
  {
    title: (duty: string) => `Enable “${duty}”`,
    help: "Check what it does before it runs without you. Each time it acts it starts an ordinary Task in your name.",
    budget: "Monthly Budget of the Workspace",
    noBudget: "None. Nothing limits what this Duty spends in a month.",
    enable: "Enable",
  },
  {
    title: (duty) => `「${duty}」を有効にする`,
    help: "あなたがいない間も動きます。内容を確かめてください。動くたびに、あなたを依頼者とする通常のタスクが始まります。",
    budget: "ワークスペースの月間予算",
    noBudget: "なし（1 か月の費用に上限がありません）",
    enable: "有効にする",
  },
);

/** The Requester reads what a Duty does before it runs unattended. */
export function EnableDialog({
  duty,
  close,
}: {
  duty: Duty;
  close: () => void;
}) {
  const copy = useCopy(text);
  const words = useCopy(dutyWords);
  const { locale } = useI18n();
  const client = useQueryClient();
  const { workspace } = useWorkspace();
  const budget = workspace.monthly_budget_nanocredits;
  const enable = useMutation({
    mutationFn: () => api.duties.enable(workspace.id, duty.id),
    onSuccess: async () => {
      close();
      await client.invalidateQueries(queries.duties(workspace.id));
    },
  });
  return (
    <Modal title={copy.title(duty.title)} close={close} wide>
      <form className={formClass} onSubmit={onSubmit(() => enable.mutate())}>
        <Hint>{copy.help}</Hint>
        <Section title={words.goal} level={3}>
          <Pre>{duty.goal}</Pre>
        </Section>
        <DutyFacts duty={duty} />
        <Facts
          items={[
            [
              copy.budget,
              budget === null
                ? copy.noBudget
                : words.credits(formatCredits(budget, locale)),
            ],
          ]}
        />
        <FormFooter
          label={copy.enable}
          pending={enable.isPending}
          error={enable.error}
          cancel={close}
        />
      </form>
    </Modal>
  );
}
