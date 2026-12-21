import { type ReactNode, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Button } from "./components/ui/button";
import { Input } from "./components/ui/input";
import { NativeSelect } from "./components/ui/native-select";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "./components/ui/table";
import { Alert, Hint, Loading } from "./components/patterns";
import { Field, Panel, useI18n } from "./ui";
import { apiFetch } from "./transport";
import { readCacheReport, type CacheReport } from "./cache-report";

const metrics = ["hit", "previous_input", "reuse", "preservation"] as const;
const groups = ["byPurpose", "byModel", "byAgent", "byRun"] as const;
const filters = [
  "model",
  "version",
  "agent",
  "run",
  "from",
  "through",
] as const;
const purposes = ["main", "summary", "auxiliary"];

/** Narrow panels repeat the column labels beside each value. Keep the
 * semantic table and the same cells for keyboard and screen reader users. */
function ReportTable({
  label,
  columns,
  rows,
}: {
  label: string;
  columns: string[];
  rows: [string, ...ReactNode[]][];
}) {
  return (
    <Table aria-label={label} className="@max-4xl:block">
      <TableHeader className="@max-4xl:sr-only">
        <TableRow>
          {columns.map((column) => (
            <TableHead key={column} className="whitespace-normal">
              {column}
            </TableHead>
          ))}
        </TableRow>
      </TableHeader>
      <TableBody className="@max-4xl:block">
        {rows.map((row) => (
          <TableRow
            key={row[0]}
            className="@max-4xl:grid @max-4xl:grid-cols-1 @max-4xl:gap-1 @max-4xl:pb-3"
          >
            {row.map((value, index) => (
              <TableCell
                key={columns[index]}
                className="whitespace-normal [overflow-wrap:anywhere] @4xl:first:max-w-72 @max-4xl:flex @max-4xl:h-auto @max-4xl:items-baseline @max-4xl:justify-between @max-4xl:gap-3 @max-4xl:px-2 @max-4xl:py-0.5 @max-4xl:text-right @max-4xl:first:mb-1 @max-4xl:first:bg-surface @max-4xl:first:py-2 @max-4xl:first:font-medium"
              >
                <span
                  aria-hidden="true"
                  className="max-w-[46%] shrink-0 text-left text-xs text-muted-foreground @4xl:hidden"
                >
                  {columns[index]}
                </span>
                <span>{value}</span>
              </TableCell>
            ))}
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}

function usePercentage() {
  const { locale, t } = useI18n();
  const percent = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: 2,
  });
  const precise = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: 6,
  });
  return (fraction: number | null, metric?: (typeof metrics)[number]) => {
    if (fraction === null) return t("cacheUnavailable");
    if (metric !== "previous_input") return percent.format(fraction);
    const value = precise.format(fraction);
    return fraction < 0.9999 && value === precise.format(0.9999)
      ? "<" + value
      : value;
  };
}

function Results({ report }: { report: CacheReport }) {
  const { locale, t } = useI18n();
  const number = new Intl.NumberFormat(locale);
  const show = usePercentage();
  const quantity = (value: number | null) =>
    value === null ? t("cacheUnavailable") : number.format(value);
  const { overall } = report;
  const counts = (n: number, d: number) =>
    number.format(n) + " / " + number.format(d);
  return (
    <div className="@container grid min-w-0 gap-3">
      <div className="flex flex-wrap items-center gap-x-5 gap-y-1 text-xs tabular-nums">
        <strong>
          {t("cacheCoverage")} {show(overall.coverage)}
        </strong>
        <span>
          {t("cacheMeasured")} {counts(overall.diagnostics, overall.attempts)}
        </span>
        <span>
          {t("cacheRejected")} {number.format(overall.rejected)}
        </span>
      </div>
      <ReportTable
        label={t("cacheTitle")}
        columns={[
          "cacheMeasure",
          "cacheRate",
          "cacheDecision",
          "cacheBound",
          "cacheCounts",
          "cacheGaps",
        ].map((key) => t(key))}
        rows={metrics.map((key) => {
          const row = overall[key];
          if (row === null)
            return [
              t("cache_" + key),
              t("cacheUnavailable"),
              t("cache_insufficient"),
              "—",
              "—",
              "—",
            ];
          return [
            t("cache_" + key),
            show(row.rate, key),
            <span
              className={
                row.verdict === "miss" ? "text-destructive" : undefined
              }
            >
              {t("cache_" + row.verdict)}
            </span>,
            row.lowerBound === row.upperBound
              ? show(row.lowerBound, key)
              : show(row.lowerBound, key) + " – " + show(row.upperBound, key),
            counts(row.numerator, row.denominator) +
              " " +
              t(key === "preservation" ? "cacheBytes" : "cacheTokens"),
            number.format(row.unknown),
          ];
        })}
      />
      <Hint>{t("cacheExplanation")}</Hint>
      <Hint>{t("cachePreviousExplanation")}</Hint>
      {overall.causes.length > 0 && (
        <ReportTable
          label={t("cacheCause")}
          columns={[t("cacheCause"), t("cacheAttempts"), t("cacheLost")]}
          rows={overall.causes.map(([cause, attempts]) => {
            const lost = overall.lost.get(cause);
            return [
              t("cache_" + cause),
              number.format(attempts),
              lost === undefined ? "—" : number.format(lost),
            ];
          })}
        />
      )}
      <div className="flex flex-wrap gap-x-5 gap-y-1 text-xs tabular-nums">
        <span>
          {t("cacheUnknownLoss")} {number.format(overall.unknownLoss)}
        </span>
        <span>
          {t("cacheOutput")} {quantity(overall.uncertainOutput)}
        </span>
        <span>
          {t("cacheSummaryBytes")} {quantity(overall.summaryBytes)}
        </span>
      </div>
      {groups.map(
        (key) =>
          report[key].length > 0 && (
            <Distribution
              key={key}
              heading={t("cache_" + key)}
              rows={report[key]}
              purpose={key === "byPurpose"}
            />
          ),
      )}
    </div>
  );
}

function Distribution({
  heading,
  rows,
  purpose,
}: {
  heading: string;
  rows: CacheReport["byRun"];
  purpose: boolean;
}) {
  const { locale, t } = useI18n();
  const [limit, setLimit] = useState(10);
  const show = usePercentage();
  return (
    <div className="grid min-w-0 gap-1">
      <ReportTable
        label={heading}
        columns={[
          heading,
          t("cacheMeasured"),
          ...metrics.map((key) => t("cache_" + key)),
        ]}
        rows={rows.slice(0, limit).map(([label, group]) => [
          purpose ? t("cache_" + label) : label,
          group.diagnostics.toLocaleString(locale) +
            " / " +
            group.attempts.toLocaleString(locale),
          ...metrics.map((key) => {
            const row = group[key];
            if (row === null) return t("cacheUnavailable");
            return show(row.rate, key) + " · " + t("cache_" + row.verdict);
          }),
        ])}
      />
      {limit < rows.length && (
        <Button
          className="justify-self-start"
          variant="outline"
          onClick={() => setLimit(limit + 25)}
        >
          {t("cacheMore")}
        </Button>
      )}
    </div>
  );
}

function QueryForm({ tenant }: { tenant: string }) {
  const { t } = useI18n();
  const [filter, setFilter] = useState("");
  const query = useQuery({
    queryKey: ["cache-diagnostics", tenant, filter],
    queryFn: async ({ signal }) =>
      readCacheReport(
        await apiFetch<unknown>(
          "/api/tenants/" +
            encodeURIComponent(tenant) +
            "/cache-diagnostics" +
            (filter ? "?" + filter : ""),
          { signal, cache: "no-store" },
        ),
      ),
    gcTime: 0,
    retry: false,
    refetchOnWindowFocus: false,
  });
  return (
    <>
      <Hint>{t("cachePeriod")}</Hint>
      <form
        className="grid items-end gap-3 sm:grid-cols-2 xl:grid-cols-4"
        onSubmit={(event) => {
          event.preventDefault();
          const params = new URLSearchParams();
          for (const [name, value] of new FormData(event.currentTarget)) {
            if (typeof value === "string" && value.trim())
              params.set(name, value.trim());
          }
          const next = params.toString();
          if (next === filter) void query.refetch();
          else setFilter(next);
        }}
      >
        {filters.map((name) => (
          <Field key={name} label={t("cache_" + name)}>
            <Input
              name={name}
              type={name === "from" || name === "through" ? "date" : "text"}
              maxLength={256}
            />
          </Field>
        ))}
        <Field label={t("cache_purpose")}>
          <NativeSelect name="purpose">
            <option value="">{t("cacheAll")}</option>
            {purposes.map((name) => (
              <option key={name} value={name}>
                {t("cache_" + name)}
              </option>
            ))}
          </NativeSelect>
        </Field>
        <Button variant="outline" type="submit" disabled={query.isFetching}>
          {t("cacheApply")}
        </Button>
      </form>
      {query.isError ? (
        <Alert>{t("cacheFailed")}</Alert>
      ) : query.isFetching ? (
        <Loading />
      ) : (
        query.data && <Results key={filter} report={query.data} />
      )}
    </>
  );
}

export function CacheDiagnostics({ tenant }: { tenant: string }) {
  const { t } = useI18n();
  const [show, setShow] = useState(false);
  return (
    <Panel
      title={t("cacheTitle")}
      action={
        <Button
          variant="outline"
          aria-expanded={show}
          onClick={() => setShow(!show)}
        >
          {t(show ? "cacheHide" : "cacheShow")}
        </Button>
      }
    >
      {show && <QueryForm tenant={tenant} />}
    </Panel>
  );
}
