/** Follows: their drawer and the link that opens the Duty form (F10). */

import type { LoadedReport } from "../api/report.ts";
import {
  followedDuties,
  type FollowSource,
  MAX_BATCH_MINUTES,
  MIN_BATCH_MINUTES,
  type OwnFollow,
} from "../domain/follow.ts";
import { type Messages, messages } from "../domain/i18n.ts";
import type { ReportsPlacementSettings } from "../domain/logic.ts";
import { html, SafeHtml } from "../lib/html.ts";
import { NOTHING, openButton, postButton, status } from "./components.ts";
import { field, formActions, radios, renderDrawerShell } from "./fields.ts";
import { DUTY_IDS_PER_PARAM, MAX_DUTY_ID_PARAMS } from "./indicators.ts";

/**
 * The template parameters of a follow's Report Duty (d15-d18), or why it cannot
 * have one. Its interval stays with the follow, where the Router reads it.
 */
export function followDutyParams(
  follow: OwnFollow,
  source: FollowSource,
  locale = "en",
): { params: Record<string, string> } | { problem: string } {
  const { data, record } = follow;
  const ids = followedDuties(data, source).map((d) => d.id);
  const chunks: string[] = [];
  for (let at = 0; at < ids.length; at += DUTY_IDS_PER_PARAM) {
    chunks.push(ids.slice(at, at + DUTY_IDS_PER_PARAM).join(","));
  }
  if (chunks.length > MAX_DUTY_ID_PARAMS) {
    return {
      problem: messages(locale).tooManyDuties(
        ids.length,
        MAX_DUTY_ID_PARAMS * DUTY_IDS_PER_PARAM,
      ),
    };
  }
  return {
    params: {
      node: record.node,
      follow_id: record.id,
      name: data.name,
      ...Object.fromEntries(
        chunks.map((chunk, i) => [
          i === 0 ? "trigger_duty_ids" : `trigger_duty_ids_${i + 1}`,
          chunk,
        ]),
      ),
    },
  };
}

export function renderFollowDutyButton(
  follow: OwnFollow,
  source: FollowSource,
  locale = "en",
): SafeHtml {
  const result = followDutyParams(follow, source, locale);
  return "problem" in result
    ? html`<span class="rp-note">${result.problem}</span>`
    : openButton(
        messages(locale).createReportDuty,
        "duty_template",
        "reports.follow",
        result.params,
        " rp-btn-primary",
      );
}

function describeFollow({ data }: OwnFollow, m: Messages): string {
  if (data.unreadable) return m.followUnreadable;
  const scope =
    data.mode === "all_followed"
      ? m.followScopeAll
      : m.followCounts(
          data.nodeIds.length,
          data.dutyIds.length,
          data.kgiIds.length,
        );
  return `${scope} · ${data.batchMinutes === null ? m.everyCompletion : m.everyMinutes(data.batchMinutes)}`;
}

function checkboxes(
  name: string,
  title: string,
  entries: ReadonlyArray<readonly [string, string]>,
  chosen: readonly string[],
): SafeHtml {
  if (entries.length === 0) return NOTHING;
  return html`<fieldset
    class="rp-field rp-checks"
    data-show-field="mode"
    data-show-values="selected"
  >
    <legend class="rp-label">${title}</legend>
    ${entries.map(
      ([value, label]) =>
        html`<label class="rp-checkbox-row"
          ><input
            type="checkbox"
            name="${name}"
            value="${value}"
            ${chosen.includes(value) ? " checked" : ""}
          /><span>${label}</span></label
        >`,
    )}
  </fieldset>`;
}

function followForm(
  loaded: LoadedReport,
  settings: ReportsPlacementSettings,
  editing: OwnFollow | null,
  m: Messages,
): SafeHtml {
  const { viewer, report, duties } = loaded;
  const current = editing?.data;
  const batch =
    current?.batchMinutes ??
    settings.default_follow_rules.default_batch_minutes;
  const action = editing
    ? `/follows/${encodeURIComponent(editing.record.id)}/edit`
    : "/follows";
  return html`<form
    class="rp-form"
    hx-post="${action}"
    hx-target="#app-content"
    hx-swap="innerHTML"
  >
    ${editing
      ? html`<input
          type="hidden"
          name="expected_version"
          value="${editing.record.version}"
        />`
      : ""}
    ${field(
      m.fFollowName,
      html`<input
        class="rp-input"
        name="name"
        maxlength="80"
        value="${current?.name ?? m.followDefaultName}"
        required
      />`,
    )}
    ${radios(
      "mode",
      m.fFollowScope,
      [
        ["all_followed", m.followAll],
        ["selected", m.followSelected],
      ],
      current?.mode ?? "all_followed",
    )}
    <p class="rp-hint" data-show-field="mode" data-show-values="all_followed">
      ${m.followAllHint}
    </p>
    ${checkboxes(
      "node_ids",
      m.fNodes,
      viewer.readableNodes.map((n) => [n, n] as const),
      current?.nodeIds ?? [],
    )}
    ${checkboxes(
      "duty_ids",
      m.fDuties,
      duties
        .filter((d) => !d.reportFollowId)
        .map((d) => [d.id, `${d.name} (${d.node})`] as const),
      current?.dutyIds ?? [],
    )}
    ${checkboxes(
      "kgi_ids",
      m.fKgis,
      report.kgis.map((k) => [k.id, `${k.name} (${k.node})`] as const),
      current?.kgiIds ?? [],
    )}
    ${field(
      m.fBatch(MIN_BATCH_MINUTES, MAX_BATCH_MINUTES),
      html`<input
        class="rp-input"
        name="batch_minutes"
        type="number"
        min="${MIN_BATCH_MINUTES}"
        max="${MAX_BATCH_MINUTES}"
        value="${batch}"
      />`,
    )}
    <label class="rp-checkbox-row">
      <input
        type="checkbox"
        name="every_time"
        value="true"
        ${current && current.batchMinutes === null ? " checked" : ""}
      />
      <span>${m.fEveryTime}</span>
    </label>
    <p class="rp-hint">${m.followPaceHint}</p>
    ${formActions(m, editing ? m.saveFollow : m.addFollow)}
  </form>`;
}

export function renderFollowDrawer(
  loaded: LoadedReport,
  settings: ReportsPlacementSettings,
  follows: readonly OwnFollow[],
  editing: OwnFollow | null,
  problem: string | null,
): SafeHtml {
  const locale = loaded.viewer.locale;
  const m = messages(locale);
  if (problem) {
    return renderDrawerShell(
      m.followTitle,
      html`<p class="rp-hint">${problem}</p>`,
      m,
    );
  }
  if (editing) {
    return renderDrawerShell(
      m.followEditTitle(editing.data.name),
      followForm(loaded, settings, editing, m),
      m,
    );
  }
  const dutyOf = (id: string) =>
    loaded.duties.find((d) => d.reportFollowId === id);
  const list = follows.map((f) => {
    const id = encodeURIComponent(f.record.id);
    const duty = dutyOf(f.record.id);
    return html`<div class="rp-list-item" data-follow-id="${f.record.id}">
      <div class="rp-item-main">
        <strong>${f.data.name}</strong>
        <div class="rp-card-meta">
          <span>${describeFollow(f, m)}</span>${duty
            ? status("ok", m.reportDuty(duty.name))
            : status("warn", m.noReportDuty)}
        </div>
      </div>
      <div class="rp-header-actions">
        ${duty ? "" : renderFollowDutyButton(f, loaded, locale)}
        <button
          type="button"
          class="rp-btn rp-btn-sm"
          hx-get="/forms/follow/${id}"
          hx-target="#drawer-slot"
        >
          ${m.edit}
        </button>
        ${postButton(m.followEnd, `/follows/${id}/end`, f.record.version)}
      </div>
    </div>`;
  });
  return renderDrawerShell(
    m.followTitle,
    html`<p class="rp-hint">${m.followHint(loaded.viewer.defaultNode ?? "")}</p>
      ${follows.length === 0
        ? ""
        : html`<h3 class="rp-drawer-subtitle">${m.followYours}</h3>
            <div class="rp-list">${list}</div>`}
      <h3 class="rp-drawer-subtitle">${m.followNew}</h3>
      ${followForm(loaded, settings, null, m)}`,
    m,
  );
}
