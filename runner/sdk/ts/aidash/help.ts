/**
 * Built-in reference topics for the TypeScript/Deno Script SDK (#1657 decision 27).
 */

import type { HelpTopic } from "./types.ts";

/** Map of help topic names to reference text. */
export const HELP_TOPICS: Record<HelpTopic, string> = {
  data: `aidash.data — Records plus 8 read-only Aidash data kinds (#1866)

  data.records        Versioned Collection Records (read/write)
  data.tasks          Tasks and Cards (effect: aidash:tasks)
  data.runs           Runs, timings, costs, output refs (effect: aidash:runs)
  data.drive          Drive files and version metadata (effect: aidash:drive)
  data.driveContent   Read Drive bytes via /api/app/drive/content (effect: aidash:drive)
  data.driveContentStream Stream Drive bytes as ReadableStream (effect: aidash:drive)
  data.people         Members and approved Agents, no email (effect: aidash:people)
  data.duties         Duty definitions and firings, no payloads (effect: aidash:duties)
  data.decisions      Viewer's pending decisions, no question text (effect: aidash:decisions)
  data.spend          Spend and Budget use in view (effect: aidash:spend)
  data.settings       Allowlisted viewer/Tenant/Node settings (effect: aidash:settings)
`,
  records: `aidash.data.records — Versioned Collection Records (#1655)

Effects: records:read (query/get/versions/aggregate), records:write (insert/update/delete/restore/batch)

  data.records.query(collection, { node, filter, sort, limit, offset, includeDeleted, includeReferences })
  data.records.get(collection, id, { node, includeDeleted })
  data.records.versions(collection, recordId, { node, limit, offset })
  data.records.aggregate(collection, aggregates, { node, filter, groupBy })
  data.records.insert(collection, data, { node, evidence, idempotencyKey })
  data.records.update(collection, id, expectedVersion, patch, { node, evidence, idempotencyKey })
  data.records.delete(collection, id, expectedVersion, { node, evidence, idempotencyKey })
  data.records.restore(collection, id, { node, evidence, idempotencyKey })
  data.records.batch(collection, operations, { node, idempotencyKey })

Repeat a write with the same idempotency key and it happens once: the answer is the first result. Another write under that key is refused.
Updates use RFC 7396 Merge Patch.
`,
  events: `aidash.events — Send, schedule, and cancel events (#1656, #1657)

  events.send(topic, payload, { node?, key?, idempotencyKey? })
  events.sendLater(topic, payload, { key, delaySeconds | deliverAt, node?, idempotencyKey? })
  events.cancel(topic, key, { node? })
`,
  tools: `aidash.tools — Inspect and call pinned registered Script tools (#1657)

  tools.get(id, version, { node? })
  tools.call("normalize-invoice@1.2.0", input, idempotencyKey?, { node? })
`,
  model: `aidash.model — Single-shot catalog-approved model call (#1657)

Declared Effect: model:<name> (no default model).
When AIDASH_SDK_MOCK_MODELS is set, responses are consumed FIFO with zero network access.

  model.generate(modelName, input, schema?, idempotencyKey?, { node?, instructions?, maxOutputTokens?, retryKey? })
`,
  agent: `aidash.agent — Run or start approved Registry / Generated Agents (#1657)

Declared Effect: agent:<name|policy>

  agent.run({ agent, title, prompt, outputSchema?, threadId?, node?, idempotencyKey?, timeoutSecs? })
  agent.run({ policyId, reason?, draft?, title, prompt, outputSchema?, threadId?, node?, idempotencyKey?, timeoutSecs? })
  agent.start({ agent, eventKey, title, prompt, outputSchema?, threadId?, node?, idempotencyKey? })
`,
  notify: `aidash.notify — Notify the person this script acts for (#1866)

Declared Effect: notify (no recipient parameter)

  notify(title, body, link?, { idempotencyKey? }?)
`,
  me: `aidash.me — Inspect acting Tenant and subject

  me()
`,
  log: `aidash.log — Structured JSON logs to stderr or GraphQL writeLog

  log.debug(message, fields?)
  log.info(message, fields?)
  log.warn(message, fields?)
  log.error(message, fields?)
  log.write(level, message, { fields? })
`,
  effects: `Declared Effects (unified vocabulary for Script tools and apps, #1657 & #1866)

  (empty list)        pure — zero Deno --allow-* permissions
  records:read        Read Collection Records
  records:write       Write Collection Records
  aidash:<kind>       tasks, runs, drive, people, duties, decisions, spend, settings
  notify              Send notice to the acting person's bell
  events:emit         Send, schedule, and cancel events
  external:<service>  Call an approved External service (disallowed in bundled apps)
  model:<name>        Call a named catalog-approved model
  agent:<name|policy> Run an approved Agent or Generation Policy (disallowed in bundled apps)
`,
  examples: `Example Script tools (JSON on stdin, JSON on stdout)

1. Pure lab measurement summary (TypeScript / Deno, zero permissions):
   const input = JSON.parse(await new Response(Deno.stdin.readable).text());
   const values: number[] = input.values;
   const mean = values.reduce((a, b) => a + b, 0) / values.length;
   console.log(JSON.stringify({ count: values.length, min: Math.min(...values), max: Math.max(...values), mean }));

2. Pure invoice ID normalization (TypeScript / Deno, zero permissions):
   const input = JSON.parse(await new Response(Deno.stdin.readable).text());
   const invoiceId = String(input.raw).trim().toUpperCase().replace(/[^A-Z0-9]+/g, "-").replace(/^-|-$/g, "");
   console.log(JSON.stringify({ invoice_id: invoiceId }));
`,
};

/**
 * Return reference documentation for the overview or a named topic.
 */
export function getHelp(topic?: string): string {
  const names = Object.keys(HELP_TOPICS) as HelpTopic[];
  if (!topic) {
    return `aidash — Script SDK (TypeScript / Deno, #1657)\n\nTopics: ${names.join(", ")}\n`;
  }
  const normalized = topic.trim().toLowerCase() as HelpTopic;
  if (!(normalized in HELP_TOPICS)) {
    throw new Error(
      `unknown help topic '${topic}'. Available topics: ${names.join(", ")}`,
    );
  }
  return HELP_TOPICS[normalized];
}
