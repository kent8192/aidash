import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate, useSearch } from "@tanstack/react-router";
import { ArrowLeft, History } from "lucide-react";
import { useState } from "react";
import { api } from "../api/client";
import { queries } from "../api/queries";
import type { AuditActor, AuditEvent } from "../api/types";
import { Loaded } from "../components/form";
import {
  EmptyState,
  Hint,
  MainColumn,
  Notice,
  RowList,
  ScreenHeader,
  StateBadge,
} from "../components/patterns";
import { Button } from "../components/ui/button";
import { Input } from "../components/ui/input";
import { formatDateTime } from "../format";
import { useTenant } from "../tenants/context";
import { Field, localized, useCopy, useI18n } from "../ui";

const copy = localized(
  {
    title: "Audit log",
    back: "Back to settings",
    about:
      "Append-only record of Tenant dependency policy edits, policy exceptions, and custom OCI image lifecycle decisions.",
    adminsOnly: "Only Tenant Owners and Administrators can view the audit log.",
    filterLabel: "Filter by subject or ID",
    filterPlaceholder: "Image ID, digest, or subject",
    applyFilter: "Filter",
    clearFilter: "Clear",
    empty: "No audit events recorded yet",
    loadOlder: "Load older",
    loadingOlder: "Loading…",
    actors: {
      person: "Person",
      configurator: "Configurator",
      operator: "Deployment operator",
      system: "System",
    } as Record<AuditActor["kind"], string>,
  },
  {
    title: "監査ログ",
    back: "設定に戻る",
    about:
      "テナントの依存関係ポリシー変更、ポリシー例外、およびカスタム OCI イメージの登録・検査・承認・失効に関する追記専用ログです。",
    adminsOnly: "監査ログはテナントのオーナーと管理者のみ閲覧できます。",
    filterLabel: "対象または ID で絞り込み",
    filterPlaceholder: "イメージ ID・ダイジェスト・対象名",
    applyFilter: "絞り込み",
    clearFilter: "クリア",
    empty: "監査イベントはまだ記録されていません",
    loadOlder: "さらに古い履歴を読み込む",
    loadingOlder: "読み込み中…",
    actors: {
      person: "ユーザー",
      configurator: "Configurator",
      operator: "デプロイメント運営者",
      system: "システム",
    } as Record<AuditActor["kind"], string>,
  },
);

const actorLabel = (
  actor: AuditActor,
  labels: Record<AuditActor["kind"], string>,
): string => {
  const base = labels[actor.kind];
  if ("name" in actor && actor.name) return `${base} (${actor.name})`;
  if ("identity_id" in actor)
    return `${base} (${actor.identity_id.slice(0, 8)})`;
  return base;
};

export const AuditPage = () => {
  const text = useCopy(copy);
  const { locale } = useI18n();
  const { tenant, administers } = useTenant();
  const search = useSearch({ from: "/signed-in/t/$tenant/audit" });
  const navigate = useNavigate({ from: "/t/$tenant/audit" });
  const subjectFilter = search.subject ?? "";
  const [draftFilter, setDraftFilter] = useState(subjectFilter);
  const [extra, setExtra] = useState<{
    subject: string;
    events: AuditEvent[];
    next: string | null;
  }>({ subject: subjectFilter, events: [], next: null });
  const [loadingOlder, setLoadingOlder] = useState(false);

  const firstPage = useQuery({
    ...queries.audit(tenant.id, {
      limit: 50,
      subject_id: subjectFilter || undefined,
    }),
    enabled: administers,
  });

  const combined =
    extra.subject === subjectFilter
      ? [...(firstPage.data?.events ?? []), ...extra.events]
      : (firstPage.data?.events ?? []);
  const nextCursor =
    extra.subject === subjectFilter && extra.events.length > 0
      ? extra.next
      : (firstPage.data?.next ?? null);

  const applyFilter = (nextSubject: string) => {
    setExtra({ subject: nextSubject, events: [], next: null });
    void navigate({
      search: nextSubject ? { subject: nextSubject } : {},
      replace: true,
    });
  };

  const loadOlder = async () => {
    if (!nextCursor || loadingOlder) return;
    setLoadingOlder(true);
    try {
      const page = await api.audit.page(tenant.id, {
        before: nextCursor,
        limit: 50,
        subject_id: subjectFilter || undefined,
      });
      setExtra((prev) => ({
        subject: subjectFilter,
        events:
          prev.subject === subjectFilter
            ? [...prev.events, ...page.events]
            : page.events,
        next: page.next,
      }));
    } finally {
      setLoadingOlder(false);
    }
  };

  return (
    <>
      <ScreenHeader
        title={text.title}
        section={tenant.label}
        actions={
          <Button asChild variant="outline" size="sm">
            <Link to="/t/$tenant/settings" params={{ tenant: tenant.id }}>
              <ArrowLeft aria-hidden />
              {text.back}
            </Link>
          </Button>
        }
      />
      <MainColumn>
        <Hint>{text.about}</Hint>
        {!administers ? (
          <Notice>{text.adminsOnly}</Notice>
        ) : (
          <>
            <form
              className="flex flex-wrap items-end gap-2"
              onSubmit={(event) => {
                event.preventDefault();
                applyFilter(draftFilter.trim());
              }}
            >
              <div className="min-w-60 flex-1">
                <Field label={text.filterLabel}>
                  <Input
                    value={draftFilter}
                    onChange={(e) => setDraftFilter(e.target.value)}
                    placeholder={text.filterPlaceholder}
                  />
                </Field>
              </div>
              <Button type="submit" variant="outline" size="sm">
                {text.applyFilter}
              </Button>
              {subjectFilter && (
                <Button
                  type="button"
                  variant="ghost"
                  size="sm"
                  onClick={() => {
                    setDraftFilter("");
                    applyFilter("");
                  }}
                >
                  {text.clearFilter}
                </Button>
              )}
            </form>
            <Loaded query={firstPage}>
              {() =>
                combined.length === 0 ? (
                  <EmptyState icon={<History />} title={text.empty} />
                ) : (
                  <>
                    <RowList>
                      {combined.map((ev) => (
                        <div
                          key={ev.id}
                          className="grid gap-1 px-2 py-2.5 text-xs"
                        >
                          <div className="flex flex-wrap items-center gap-2">
                            <StateBadge tone="neutral">{ev.action}</StateBadge>
                            <span className="font-medium text-foreground">
                              {actorLabel(ev.actor, text.actors)}
                            </span>
                            <time
                              dateTime={ev.recorded_at}
                              className="ml-auto tabular text-faint"
                            >
                              {formatDateTime(ev.recorded_at, locale)}
                            </time>
                          </div>
                          <div className="grid gap-0.5 font-mono text-[11px] text-muted-foreground">
                            <span>{JSON.stringify(ev.target)}</span>
                            {Object.keys(ev.details).length > 0 && (
                              <span className="text-faint">
                                {JSON.stringify(ev.details)}
                              </span>
                            )}
                          </div>
                        </div>
                      ))}
                    </RowList>
                    {nextCursor && (
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        disabled={loadingOlder}
                        onClick={() => void loadOlder()}
                      >
                        {loadingOlder ? text.loadingOlder : text.loadOlder}
                      </Button>
                    )}
                  </>
                )
              }
            </Loaded>
          </>
        )}
      </MainColumn>
    </>
  );
};
