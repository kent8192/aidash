import { useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { NativeSelect } from "../components/ui/native-select";
import { humanAnswer } from "../generated/aidash";
import type { ConnectionAction } from "../notifications/connection";
import { ApiError, apiFetch } from "../transport";
import type { Locale } from "../ui";
import { connect } from "./connect";
import { connectionError, outcomeMessage } from "./install";

export function ConnectionRequestActions({
  action,
  locale,
  canSaveTenantKey,
  onResolved,
  inline = false,
}: {
  action: ConnectionAction;
  locale: Locale;
  canSaveTenantKey: boolean;
  onResolved?: () => void | Promise<void>;
  inline?: boolean;
}) {
  const client = useQueryClient();
  const [busy, setBusy] = useState(false);
  const [showKey, setShowKey] = useState(false);
  const [value, setValue] = useState("");
  const [owner, setOwner] = useState<"me" | "tenant">("me");
  const ja = locale === "ja-JP";
  const allowTenantOwner = canSaveTenantKey && !action.key?.personalOnly;

  async function refresh() {
    await Promise.all([
      client.invalidateQueries({ queryKey: ["state"] }),
      client.invalidateQueries({ queryKey: ["mesh"] }),
      client.invalidateQueries({ queryKey: ["thread"] }),
      client.invalidateQueries({ queryKey: ["human-request"] }),
    ]);
    await onResolved?.();
  }

  async function saveKey() {
    if (!action.key || !value || busy) return;
    setBusy(true);
    const key = value;
    setValue("");
    try {
      const url = `/api/tenants/${encodeURIComponent(action.tenant)}/secrets/${encodeURIComponent(action.key.name)}`;
      const selected = allowTenantOwner ? owner : "me";
      const revision = await apiFetch<{ revision: number }>(
        `${url}?owner=${selected}`,
      ).then(
        (metadata) => metadata.revision,
        (error: unknown) => {
          if (error instanceof ApiError && error.status === 404) return 0;
          throw error;
        },
      );
      await apiFetch(url, {
        method: "PUT",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          owner: selected,
          expected_revision: revision,
          hosts: [new URL(action.resource).hostname],
          value: key,
        }),
      });
      await humanAnswer(action.key.requestId, { connected: true });
      setShowKey(false);
      await refresh();
    } catch (error) {
      toast.error(connectionError(error, ja));
    } finally {
      setBusy(false);
    }
  }

  if (showKey) {
    return (
      <form
        className={inline ? "mt-2.5 grid gap-2" : "grid shrink-0 gap-1 py-2"}
        onSubmit={(event) => {
          event.preventDefault();
          void saveKey();
        }}
      >
        <Input
          type="password"
          autoComplete="off"
          aria-label={ja ? "API キー" : "API key"}
          value={value}
          onChange={(event) => setValue(event.target.value)}
          required
        />
        {allowTenantOwner && (
          <NativeSelect
            aria-label={ja ? "キーの所有者" : "Key owner"}
            value={owner}
            onChange={(event) =>
              setOwner(event.target.value === "tenant" ? "tenant" : "me")
            }
          >
            <option value="me">{ja ? "個人" : "Personal"}</option>
            <option value="tenant">{ja ? "Tenant 共有" : "Tenant"}</option>
          </NativeSelect>
        )}
        <div className={inline ? "flex flex-wrap gap-1.5" : "grid gap-1"}>
          <Button type="submit" size="sm" disabled={busy}>
            {ja ? "保存して再開" : "Save and resume"}
          </Button>
          <Button
            type="button"
            variant="ghost"
            size="sm"
            disabled={busy}
            onClick={() => {
              setValue("");
              setShowKey(false);
            }}
          >
            {ja ? "戻る" : "Back"}
          </Button>
        </div>
      </form>
    );
  }

  return (
    <div
      className={
        inline
          ? "flex flex-wrap items-center gap-1.5"
          : "flex shrink-0 flex-col gap-1"
      }
    >
      <Button
        type="button"
        variant={inline ? "default" : "outline"}
        size="sm"
        disabled={busy}
        onClick={() => {
          setBusy(true);
          void connect(action)
            .then(async (outcome) => {
              const message = outcomeMessage(outcome, ja);
              if (message) toast(message);
              if (outcome === "connected" || outcome === "reconnected") {
                await refresh();
              }
            })
            .catch((reason: unknown) =>
              toast.error(connectionError(reason, ja)),
            )
            .finally(() => setBusy(false));
        }}
      >
        {ja ? "接続する" : "Connect"}
      </Button>
      {action.key && (
        <Button
          type="button"
          variant={inline ? "outline" : "ghost"}
          size="sm"
          onClick={() => setShowKey(true)}
          disabled={busy}
        >
          {ja ? "API キーを入力" : "Enter API key"}
        </Button>
      )}
    </div>
  );
}
