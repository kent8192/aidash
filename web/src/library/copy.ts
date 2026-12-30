import { localized } from "../ui";
import type { LibraryKind } from "./model";

export const libraryCopy = localized<{
  show: string;
  kinds: Record<LibraryKind, string>;
}>(
  {
    show: "Library section",
    kinds: { files: "Files", memory: "Memory", collections: "Collections" },
  },
  {
    show: "表示カテゴリ",
    kinds: {
      files: "ファイル",
      memory: "メモリ",
      collections: "コレクション",
    },
  },
);
