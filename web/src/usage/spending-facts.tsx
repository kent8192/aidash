import type { Spending } from "../api/types";
import { Facts, type Fact } from "../components/patterns";
import { formatCount, formatCredits } from "../format";
import { localized, useCopy, useI18n } from "../ui";
import { costWords } from "./model";

const text = localized(
  { spent: "Spent", input: "Input tokens", output: "Output tokens" },
  { spent: "利用額", input: "入力トークン", output: "出力トークン" },
);

/** What calls cost together, and the calls that no amount stands for. */
export const SpendingFacts = ({ spending }: { spending: Spending }) => {
  const copy = useCopy(text);
  const words = useCopy(costWords);
  const { locale } = useI18n();
  const facts: Fact[] = [
    [
      copy.spent,
      words.credits(formatCredits(spending.spent_nanocredits, locale)),
      true,
    ],
  ];
  if (spending.included_calls > 0)
    facts.push([words.included, words.calls(spending.included_calls), true]);
  if (spending.unknown_cost_calls > 0)
    facts.push([words.unknown, words.calls(spending.unknown_cost_calls), true]);
  facts.push(
    [copy.input, formatCount(spending.input_tokens, locale), true],
    [copy.output, formatCount(spending.output_tokens, locale), true],
  );
  return <Facts items={facts} />;
};
