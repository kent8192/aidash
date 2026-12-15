import { useState } from "react";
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

const metrics = ["hit", "reuse", "preservation"] as const;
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

function Results({ report }: { report: CacheReport }) {
  const { locale, t } = useI18n();
  const number = new Intl.NumberFormat(locale);
  const percent = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: 2,
  });
  const show = (fraction: number | null) =>
    fraction === null ? t("cacheUnavailable") : percent.format(fraction);
  const { overall } = report;
  const counts = (n: number, d: number) =>
    number.format(n) + " / " + number.format(d);
  return (
    <>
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
      <Table aria-label={t("cacheTitle")}>
        <TableHeader>
          <TableRow>
            {[
              "cacheMeasure",
              "cacheRate",
              "cacheBound",
              "cacheCounts",
              "cacheGaps",
              "cacheDecision",
            ].map((key) => (
              <TableHead key={key}>{t(key)}</TableHead>
            ))}
          </TableRow>
        </TableHeader>
        <TableBody>
          {metrics.map((key) => {
            const row = overall[key];
            return (
              <TableRow key={key}>
                <TableCell>{t("cache_" + key)}</TableCell>
                <TableCell>{show(row.rate)}</TableCell>
                <TableCell>
                  {row.lowerBound === row.upperBound
                    ? show(row.lowerBound)
                    : show(row.lowerBound) + " – " + show(row.upperBound)}
                </TableCell>
                <TableCell>
                  {counts(row.numerator, row.denominator)}{" "}
                  {t(key === "preservation" ? "cacheBytes" : "cacheTokens")}
                </TableCell>
                <TableCell>{number.format(row.unknown)}</TableCell>
                <TableCell
                  className={
                    row.verdict === "miss" ? "text-destructive" : undefined
                  }
                >
                  {t("cache_" + row.verdict)}
                </TableCell>
              </TableRow>
            );
          })}
        </TableBody>
      </Table>
      <Hint>{t("cacheExplanation")}</Hint>
      {overall.causes.length > 0 && (
        <Table aria-label={t("cacheCause")}>
          <TableHeader>
            <TableRow>
              <TableHead>{t("cacheCause")}</TableHead>
              <TableHead>{t("cacheAttempts")}</TableHead>
              <TableHead>{t("cacheLost")}</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {overall.causes.map(([cause, attempts]) => {
              const lost = overall.lost.get(cause);
              return (
                <TableRow key={cause}>
                  <TableCell>{t("cache_" + cause)}</TableCell>
                  <TableCell>{number.format(attempts)}</TableCell>
                  <TableCell>
                    {lost === undefined ? "—" : number.format(lost)}
                  </TableCell>
                </TableRow>
              );
            })}
          </TableBody>
        </Table>
      )}
      <div className="flex flex-wrap gap-x-5 gap-y-1 text-xs tabular-nums">
        <span>
          {t("cacheUnknownLoss")} {number.format(overall.unknownLoss)}
        </span>
        <span>
          {t("cacheOutput")} {number.format(overall.uncertainOutput)}
        </span>
        <span>
          {t("cacheSummaryBytes")} {number.format(overall.summaryBytes)}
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
    </>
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
  const percent = new Intl.NumberFormat(locale, {
    style: "percent",
    maximumFractionDigits: 2,
  });
  return (
    <div className="grid min-w-0 gap-1">
      <Table aria-label={heading}>
        <TableHeader>
          <TableRow>
            <TableHead>{heading}</TableHead>
            <TableHead>{t("cacheMeasured")}</TableHead>
            {metrics.map((key) => (
              <TableHead key={key}>{t("cache_" + key)}</TableHead>
            ))}
          </TableRow>
        </TableHeader>
        <TableBody>
          {rows.slice(0, limit).map(([label, group]) => (
            <TableRow key={label}>
              <TableCell className="max-w-72 whitespace-normal [overflow-wrap:anywhere]">
                {purpose ? t("cache_" + label) : label}
              </TableCell>
              <TableCell>
                {group.diagnostics.toLocaleString(locale)} /{" "}
                {group.attempts.toLocaleString(locale)}
              </TableCell>
              {metrics.map((key) => {
                const row = group[key];
                return (
                  <TableCell key={key}>
                    {row.rate === null
                      ? t("cacheUnavailable")
                      : percent.format(row.rate)}{" "}
                    · {t("cache_" + row.verdict)}
                  </TableCell>
                );
              })}
            </TableRow>
          ))}
        </TableBody>
      </Table>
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
