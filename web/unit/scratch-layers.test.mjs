import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import {
  discardKeys,
  preservationBlockedText,
  readableVersionText,
  showUnsavedNotice,
  volumeStatusNotice,
} from "../src/scratch-layers.ts";

const locales = {
  "en-US": JSON.parse(
    readFileSync(new URL("../src/locales/en-US.json", import.meta.url), "utf8"),
  ),
  "ja-JP": JSON.parse(
    readFileSync(new URL("../src/locales/ja-JP.json", import.meta.url), "utf8"),
  ),
};

function makeTranslator(localeName) {
  const dict = locales[localeName];
  return (key) => {
    assert.equal(
      typeof dict[key],
      "string",
      `missing ${localeName} key: ${key}`,
    );
    return dict[key];
  };
}

for (const [localeName, dict] of Object.entries(locales)) {
  const t = makeTranslator(localeName);

  test(`volumeStatusNotice handles known statuses and reasons (${localeName})`, () => {
    const preserving = volumeStatusNotice(t, {
      volume_status: "preserving",
      volume_reason: "awaiting evidence snapshot",
    });
    assert.deepEqual(preserving, {
      tone: "notice",
      text: dict.scratchLayerPreserving,
    });

    const unidentified = volumeStatusNotice(t, {
      volume_status: "unidentified",
      volume_reason: "pvc uid mismatch",
    });
    assert.deepEqual(unidentified, {
      tone: "notice",
      text: dict.scratchLayerUnidentified,
    });

    const missing = volumeStatusNotice(t, {
      volume_status: "missing",
      volume_reason: "released after preservation",
    });
    assert.deepEqual(missing, {
      tone: "hint",
      text: dict.scratchLayerMissing,
    });
  });

  test(`a discarded missing volume without a readable copy shows only the discard status (${localeName})`, () => {
    const layer = {
      volume_status: "missing",
      volume_reason: "Discarded before preservation finished",
      discarded_at: "2026-01-01T00:00:00Z",
      readable_version: false,
    };
    assert.equal(volumeStatusNotice(t, layer), null);
    assert.equal(
      t(discardKeys(layer).discarded),
      dict.scratchLayerDiscardedPreserved,
    );
    assert.equal(
      readableVersionText(t, layer),
      dict.scratchLayerReadableUnavailable,
    );
  });

  test(`volumeStatusNotice handles fallback, blank reason, and absent status (${localeName})`, () => {
    assert.deepEqual(
      volumeStatusNotice(t, {
        volume_status: "custom_state",
        volume_reason: "   ",
      }),
      {
        tone: "notice",
        text: "custom_state",
      },
    );

    assert.deepEqual(
      volumeStatusNotice(t, {
        volume_status: null,
        volume_reason: "manual inspection note",
      }),
      {
        tone: "notice",
        text: "manual inspection note",
      },
    );

    assert.equal(
      volumeStatusNotice(t, {
        volume_status: null,
        volume_reason: null,
      }),
      null,
    );
  });

  test(`readableVersionText handles boolean, null, and undefined (${localeName})`, () => {
    assert.equal(
      readableVersionText(t, { readable_version: true }),
      dict.scratchLayerReadableAvailable,
    );
    assert.equal(
      readableVersionText(t, { readable_version: false }),
      dict.scratchLayerReadableUnavailable,
    );
    assert.equal(readableVersionText(t, { readable_version: null }), null);
    assert.equal(readableVersionText(t, {}), null);
  });

  test(`scratchLayerSaveAgain is localized (${localeName})`, () => {
    assert.ok(t("scratchLayerSaveAgain").length > 0);
  });
}

test("showUnsavedNotice suppresses generic unsaved notice when volume_status or discarded_at is present", () => {
  assert.equal(
    showUnsavedNotice({
      unsaved: true,
      discarded_at: null,
      volume_status: null,
    }),
    true,
  );
  assert.equal(
    showUnsavedNotice({
      unsaved: false,
      discarded_at: null,
      volume_status: null,
    }),
    false,
  );
  assert.equal(
    showUnsavedNotice({
      unsaved: true,
      discarded_at: "2026-01-01T00:00:00Z",
      volume_status: null,
    }),
    false,
  );
  assert.equal(
    showUnsavedNotice({
      unsaved: true,
      discarded_at: null,
      volume_status: "preserving",
    }),
    false,
  );
});

test("preservationBlockedText shows a blocked preservation reason only while preserving (#1710)", () => {
  for (const name of Object.keys(locales)) {
    const t = makeTranslator(name);
    const text = preservationBlockedText(t, {
      volume_status: "preserving",
      preservation_blocked: "A prior Runner archive location is unconfirmed",
    });
    assert.ok(
      text.includes("A prior Runner archive location is unconfirmed"),
      text,
    );
    assert.equal(
      preservationBlockedText(t, {
        volume_status: "missing",
        preservation_blocked: "stale",
      }),
      null,
    );
    assert.equal(
      preservationBlockedText(t, {
        volume_status: "preserving",
        preservation_blocked: " ",
      }),
      null,
    );
  }
  assert.equal(
    discardKeys({ volume_status: "preserving" }).confirm,
    "scratchLayerDiscardPreservingConfirm",
  );
  assert.equal(
    discardKeys({ volume_status: null }).discarded,
    "scratchLayerDiscarded",
  );
});
