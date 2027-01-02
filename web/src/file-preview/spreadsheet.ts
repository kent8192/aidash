import { parseCsv } from "./csv.ts";
import { parseXlsx } from "./xlsx.ts";
import type {
  SpreadsheetKind,
  SpreadsheetLimits,
  SpreadsheetWorkbook,
} from "./spreadsheet-types.ts";

/** Entry point shared by the Web Worker and the unit tests. */
export const parseSpreadsheet = async (
  kind: SpreadsheetKind,
  bytes: ArrayBuffer,
  fileName: string,
  limits?: SpreadsheetLimits,
): Promise<SpreadsheetWorkbook> => {
  switch (kind) {
    case "csv":
      return parseCsv(bytes, { fileName, limits });
    case "tsv":
      return {
        ...parseCsv(bytes, { fileName, limits, delimiter: "\t" }),
        kind,
      };
    case "xlsx":
      return parseXlsx(bytes, { limits });
  }
};
