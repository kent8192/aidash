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
    reference: "References Record in",
    types: {
      text: "Text",
      number: "Number",
      integer: "Integer",
      boolean: "Boolean",
      datetime: "Date & time",
    },
  },
  {
    required: "必須",
    unique: "一意制約",
    reference: "参照先コレクション",
    types: {
      text: "テキスト",
      number: "数値",
      integer: "整数",
      boolean: "真偽値",
      datetime: "日時",
    },
  },
);
