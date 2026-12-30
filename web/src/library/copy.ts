import { localized } from "../ui";
import type { LibraryKind } from "./model";

export const libraryCopy = localized<{
  show: string;
  kinds: Record<LibraryKind, string>;
}>(
  {
    show: "What to show",
    kinds: { files: "Files", memory: "Memory", collections: "Collections" },
  },
  {
    show: "表示する種類",
    kinds: {
      files: "ファイル",
      memory: "メモリー",
      collections: "コレクション",
    },
  },
);
