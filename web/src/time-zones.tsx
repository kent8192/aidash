import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { Button } from "./components/ui/button";
import { NativeSelect } from "./components/ui/native-select";
import { apiFetch } from "./transport";
import { useI18n } from "./ui";

/** The signed-in person's zones in one Tenant (#1867). */
export type TimeZones = {
  own: string | null;
  tenant_default: string;
  effective: string;
};

const timeZoneKey = (tenant: string | null) => ["time-zone", tenant] as const;
const mineUrl = (tenant: string) =>
  `/api/tenants/${encodeURIComponent(tenant)}/time-zone/mine`;
const json = { "Content-Type": "application/json" };

/** The browser's IANA zone, such as `Asia/Tokyo`, when it reports one. */
export function browserTimeZone(): string | undefined {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || undefined;
  } catch {
    return undefined;
  }
}

/** The zones a person can pick: UTC, every zone the browser knows, and the
 *  current choice, which an older browser's list may lack. */
export function timeZoneChoices(current: string | undefined): string[] {
  const known =
    typeof Intl.supportedValuesOf === "function"
      ? Intl.supportedValuesOf("timeZone")
      : [];
  const rest = new Set(known);
  if (current) rest.add(current);
  rest.delete("UTC");
  return ["UTC", ...[...rest].sort()];
}

/** The signed-in person's zones; every reader of one Tenant shares the entry.
 *  `data` is set only when the answer has the expected shape. */
export function useTimeZones(tenant: string | null) {
  return useQuery({
    select: (value: TimeZones) =>
      typeof value?.effective === "string" ? value : undefined,
    queryKey: timeZoneKey(tenant),
    queryFn: () => apiFetch<TimeZones>(mineUrl(tenant!)),
    enabled: tenant !== null,
    retry: false,
  });
}

function useSetTimeZone(tenant: string | null) {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (change: { time_zone: string; if_unset?: boolean }) =>
      apiFetch<TimeZones>(mineUrl(tenant!), {
        method: "POST",
        headers: json,
        body: JSON.stringify(change),
      }),
    onSuccess: (value) => client.setQueryData(timeZoneKey(tenant), value),
  });
}

/** Records the browser's zone for a person who has none yet. `if_unset` keeps
 *  a zone the person chose on another device. */
export function useCaptureTimeZone(tenant: string | null) {
  const zones = useTimeZones(tenant);
  const { mutate } = useSetTimeZone(tenant);
  const missing = zones.data?.own === null;
  useEffect(() => {
    if (tenant === null || !missing) return;
    const zone = browserTimeZone();
    // A zone the server does not know stays unset; the person can pick one.
    if (zone) mutate({ time_zone: zone, if_unset: true });
  }, [tenant, missing, mutate]);
}

/** The account menu's zone picker. */
export function TimeZoneSelect({ tenant }: { tenant: string }) {
  const { locale } = useI18n();
  const english = locale === "en-US";
  const zones = useTimeZones(tenant);
  const update = useSetTimeZone(tenant);
  if (!zones.data) return null;
  const value = zones.data.own ?? zones.data.effective;
  return (
    <>
      <label>
        <span className="sr-only">
          {english ? "Your time zone" : "あなたのタイムゾーン"}
        </span>
        <NativeSelect
          data-testid="time-zone-selector"
          value={value}
          disabled={update.isPending}
          onChange={(event) => update.mutate({ time_zone: event.target.value })}
          className="text-xs"
        >
          {timeZoneChoices(value).map((zone) => (
            <option key={zone} value={zone}>
              {zone}
            </option>
          ))}
        </NativeSelect>
      </label>
      {update.isError && (
        <span role="alert" className="text-xs text-destructive">
          {english
            ? "Could not save your time zone."
            : "タイムゾーンを保存できませんでした。"}
        </span>
      )}
    </>
  );
}

/** A Tenant Administrator's form for the zone of people who have none. */
export function TenantTimeZoneForm({ tenant }: { tenant: string }) {
  const zones = useTimeZones(tenant);
  if (!zones.data) return null;
  // Keyed by the saved default, so a change elsewhere resets the draft.
  return (
    <TenantTimeZoneDraft
      key={zones.data.tenant_default}
      tenant={tenant}
      saved={zones.data.tenant_default}
    />
  );
}

function TenantTimeZoneDraft({
  tenant,
  saved,
}: {
  tenant: string;
  saved: string;
}) {
  const { locale } = useI18n();
  const english = locale === "en-US";
  const client = useQueryClient();
  const [value, setValue] = useState(saved);
  const update = useMutation({
    mutationFn: (time_zone: string) =>
      apiFetch(`/api/tenants/${encodeURIComponent(tenant)}/time-zone`, {
        method: "PUT",
        headers: json,
        body: JSON.stringify({ time_zone }),
      }),
    onSuccess: () =>
      client.invalidateQueries({ queryKey: timeZoneKey(tenant) }),
  });
  return (
    <form
      className="flex flex-wrap items-end gap-2"
      onSubmit={(event) => {
        event.preventDefault();
        update.mutate(value);
      }}
    >
      <label className="grid flex-1 gap-1 text-xs font-medium text-muted-foreground">
        {english
          ? "Default time zone for people who have not chosen one"
          : "タイムゾーン未設定の人に使う既定値"}
        <NativeSelect
          data-testid="tenant-time-zone-selector"
          value={value}
          onChange={(event) => setValue(event.target.value)}
        >
          {timeZoneChoices(value).map((zone) => (
            <option key={zone} value={zone}>
              {zone}
            </option>
          ))}
        </NativeSelect>
      </label>
      <Button
        type="submit"
        size="sm"
        variant="outline"
        disabled={update.isPending || value === saved}
      >
        {english ? "Save" : "保存"}
      </Button>
      {update.isError && (
        <p role="alert" className="basis-full text-xs text-destructive">
          {update.error instanceof Error
            ? update.error.message
            : String(update.error)}
        </p>
      )}
    </form>
  );
}
