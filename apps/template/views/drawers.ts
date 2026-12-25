/**
 * HTMX drawer form fragments (`GET /forms/*`).
 */

import { ITEM_STATUSES } from "../domain/model.ts";
import { html, joinHtml, type SafeHtml } from "../lib/html.ts";
import { drawerShell } from "./components.ts";

export function renderNewItemDrawer(collection: string): SafeHtml {
  const statusOptions = joinHtml(
    ITEM_STATUSES.map(
      (status) =>
        html`<option value="${status}">${status.replace("_", " ")}</option>`,
    ),
  );

  return drawerShell(
    "New item",
    html`<p class="app-muted">
        Saves a versioned record in collection <code>${collection}</code>.
      </p>
      <div id="drawer-error" data-aidash-notice role="alert"></div>
      <form class="app-form" hx-post="/items" hx-target="#drawer-error">
        <label class="app-field">
          <span>Title</span>
          <input
            type="text"
            name="title"
            required
            autofocus
            maxlength="200"
            placeholder="Describe this item"
          />
        </label>
        <label class="app-field">
          <span>Status</span>
          <select name="status">
            ${statusOptions}
          </select>
        </label>
        <label class="app-field">
          <span>Notes (optional)</span>
          <textarea name="notes" rows="3" maxlength="2000"></textarea>
        </label>
        <div class="app-form-actions">
          <button
            type="button"
            class="app-btn"
            command="close"
            commandfor="drawer"
          >
            Cancel
          </button>
          <button type="submit" class="app-btn app-btn-primary">Create</button>
        </div>
      </form>`,
  );
}
