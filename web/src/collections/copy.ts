import { localized } from "../ui";

export const valueTypes = [
  "text",
  "number",
  "integer",
  "boolean",
  "datetime",
] as const;
export type ValueType = (typeof valueTypes)[number];

type Words = {
  required: string;
  unique: string;
  reference: string;
  types: Record<ValueType, string>;
};
/** Words for the Rules that every Record of a Collection has to keep. */
export const ruleWords = localized<Words>(
  {
    required: "Required",
    unique: "Unique",
    reference: "Refers to a Record of",
    types: {
      text: "Text",
      number: "Number",
      integer: "Whole number",
      boolean: "Yes or no",
      datetime: "Date and time",
    },
  },
  {
    required: "必須",
    unique: "重複不可",
    reference: "次のコレクションのレコードを参照",
    types: {
      text: "文字列",
      number: "数値",
      integer: "整数",
      boolean: "はい / いいえ",
      datetime: "日時",
    },
  },
);
