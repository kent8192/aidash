# Aidash native migration history

For #2607 (ADR 0273), `identity/0208_judgment_settings` (after
`identity/0207_read_recheck_indexes`) adds the nullable JSONB column
`tenants.judgment_settings` for Goal Judge investigation defaults, Tenant
ceilings, and per-Task/per-queue overrides, plus the conditional
`cell_notice_judgment_settings` trigger so Cell cache invalidation fires on
updates. Adding the PostgreSQL conditional trigger uses raw SQL because
Reinhardt migrations cannot express `WHEN (OLD IS DISTINCT FROM NEW)` triggers;
reversal drops the trigger and column. `execution/0350_judgment_layers` (after
`execution/0349_first_pod_refusals`) adds the nullable UUID column
`execution_task_layers.judgment_source` to bind isolated Judge test Layers to
their source Layer without folding back; it uses only typed Reinhardt operations.

For ADR 0278, `execution/0347_runner_journal_schema` (after
`execution/0346_card_effects_card_relation`) creates the dedicated `runner`
schema, revokes public schema access, and creates `runner.leader_leases`,
`runner.journal_entries`, and `runner.allocation_receipts` with partial indexes
for pending and active receipts. The step uses raw SQL because Reinhardt has no
typed operation for creating a schema outside `public` or revoking `PUBLIC`
schema privileges. Reversal drops the indexes, tables, and `runner` schema.

For #1856 and #2137 (ADR 0268), `registry/0145_deferred_exposure` follows
`registry/0144_model_family`. It removes retired Skill defaults from saved
definitions, requests and drafts, and wraps PostgreSQL validators to require
deferred exposure and an instructional bootstrap. Rolling back restores
validation only.

For ADR 0270, `registry/0144_model_family` (after `registry/0143_script_tools_state`)
extends the `registry_model_config` key allowlist with `model_family` and adds
the `registry_model_family` CHECK constraint allowing optional lowercase family
identifiers on `openai_compatible` Keyless models. It is database-only raw SQL
because Reinhardt migrations cannot edit catalog-derived JSONB CHECK
constraints. Reversal refuses while any Definition carries `model_family`, drops
`registry_model_family`, and removes `model_family` from `registry_model_config`.
For mixed-version rollout/rollback compatibility of `tenants.goal_judge_model`,
empty policies store `NULL`, single-model non-strict policies keep the legacy
`EntityRef` JSON object, and the extended `{models, require_distinct_judge_family}`
object is written only for multi-model or `require_distinct_judge_family = true`
policies. Do not roll back to pre-ADR-0270 readers while any Tenant row holds
that extended object. `AdoptedVerdictRef.same_family_judge` omits `false` on the
wire so ordinary verdicts remain compatible with strict `deny_unknown_fields`
readers; mixed-version Homes must retain `same_family_judge: true` before
enabling fallback judgment on remote Workers.

For ADR 0267, `registry/0139_prompt_cache_ttl` (after
`registry/0138_retire_exposure_budgets_and_unload`) wraps `public.aidash_agent_bindings_is_valid(jsonb)`
to admit optional `prompt_cache_ttl` (`"auto"`, `"5m"`, `"1h"`, or `null`) on
stored Agent definitions. Replacing the PostgreSQL validation function requires
SQL DDL because Reinhardt has no typed operation for PL/pgSQL function bodies.
Reversal restores the prior validator and fails while any stored Agent
definition still declares `prompt_cache_ttl`.

For #2299 (ADR 0272), `registry/0138_retire_exposure_budgets_and_unload` (after
`registry/0137_retire_memory_providers_and_normalization`) strips the retired
`metadata_bytes`, `schema_bytes`, and `skill_bytes` fields from `deferred@1`
Agent definitions in `registry`, `registry_requests`, `agent_drafts`,
`generation_policies`, `generation_policy_history`, and `generation_requests`,
removes any bindings to `aidash.capability_unload`, re-pins explicit `1.0.0`
exposure tool bindings to `1.1.0` in mutable future-registration inputs
(`agent_drafts`, `generation_policies`, `generation_policy_history`, and
`generation_requests`), clears stale `binding_normalization` metadata on
rewritten rows or rows whose saved normalization still pins retired
`aidash.capability_unload`, and wraps `aidash_agent_bindings_is_valid` to reject
those retired exposure budget keys.
For rewritten native Agents, the nullable `registry.pre_0138_metadata` column
retains the original definition under the same Tenant scope. Marketplace
resolution requires both the frozen digest of that definition and the exact
migration result in the live catalog. Rollback holds the Registry write lock
and refuses to overwrite a definition changed since migration. It restores
unchanged native definitions before dropping the column and rewrite functions. Installed Agents already have immutable revisions.
It intentionally leaves `aidash_descriptor_is_valid` permissive for existing
historical `aidash.capability_unload@1.0.0` tool rows so Cell moves, shared
refreshes, and backup restores copy them without CHECK violations, while API
registration and Run execution refuse `capability_unload`. It uses raw SQL
because PostgreSQL validation function bodies and ordinality-preserving JSONB
array rewrites have no typed Reinhardt operations. Deploy upgraded binaries
across all workers before admitting new post-0138 `deferred@1` Runs (pre-0138
binaries still expect `aidash.capability_unload` and `1.0.0` exposure pins in
`BindingSnapshot::validate()`). Reversal is an offline/quiesced operation: stop
all writers and admissions before reversing, and never restart pre-0138 binaries
during post-0138 writes, because table scans alone do not fence concurrent
admissions. Reversal guards against any post-0138 `deferred@1` Agent
normalizations or `1.1.0` exposure pins (omitting `aidash.capability_unload`)
in `public.registry`, `public.registry_requests`, `public.agent_drafts`,
`public.generation_requests`, `public.generation_policies`, and
`public.generation_policy_history`, as well as post-0138 `deferred@1` Runs in
`public.task_executions` (or pre-0150 `public.runs`), with SQLSTATE `55000`,
and restores the previous Agent validator cleanly before any post-0138
admissions exist.

For #1981 (ADR 0241, ADR 0242), `knowledge/0088_retire_legacy_hindsight` (after
`knowledge/0087_memory_reconciliation_state` and
`execution/0335_journal_maintenance`) drops the tables of the retired Hindsight
engine, with the Tenant sharing setting that only it read, and ends its queued jobs. The stored Memory units are not converted, so they are
lost. The step is raw SQL: the tables carry forced row policies, composite keys,
PGroonga indexes, triggers and row-lock functions that a typed DropTable cannot
drop or recreate. Reversal recreates the empty schema, not the rows.
`knowledge/0089_retire_legacy_hindsight_state` records the ORM state without DDL.
`registry/0136_retire_memory_tools` (after `registry/0135_extraction_claims`)
rewrites saved Agent definitions, Registry Requests and Agent drafts: a removed
legacy Memory tool becomes its successor, and a Binding to one goes. It is raw SQL
because Reinhardt Query has no set-returning function in FROM. Reversal changes
nothing: the rewritten definitions are also valid under the older schema.
`registry/0137_retire_memory_providers_and_normalization` (after
`registry/0136_retire_memory_tools`) is an idempotent follow-up that removes
retired non-Built-in Memory Provider bindings while keeping automatic-context
bindings (`schema_version`) and Built-in Memory (`aidash.memory@1.0.0`), and
clears stale `binding_normalization` caches on rewritten Agents.
`knowledge/0090_repair_retired_memory_provenance` (after
`knowledge/0089_retire_legacy_hindsight_state`) is an idempotent follow-up that
backfills fail-closed `restricted_threads` (`[]` when provenance is incomplete
or malformed) on pre-retirement Personal sources and retroactively repairs or
withdraws legacy `memory_edit` sources and shared documents tainted by Drive
prefix read dependencies or missing Run evidence.

For ADR 0262, `knowledge/0086_memory_reconciliation` extends
`memory_dreaming_routes` (`configured_by`, `configured_node`,
`reconciliation_mode`, `next_reconciliation`) and `memory_sources` (`canonical_source_key`,
`effective_at`), creates the five
Memory Reconciliation tables (`memory_fact_supersessions`,
`memory_fact_supersession_sources`, `memory_fact_undo_pins`,
`memory_reconciliation_states` and `memory_verified_counter_evidence`) with
typed Reinhardt operations after `knowledge/0085_memory_hint_sources`,
and enables and forces the `tenant_isolation` row-level security policy on all
five tables. Reinhardt has no typed operation for PostgreSQL row-level security
policies, so the forward and reverse RLS DDL live in SQL assets under
`knowledge/sql/`. `knowledge/0087_memory_reconciliation_state` registers ORM
migration state for the added columns and five tables without issuing DDL.

For #1866, `workspaces/0150_app_aidash_data` creates `app_notifications`,
`app_run_reads` (referencing `task_executions(tenant, id)`) and
`app_read_audit` (with partial unique indexes that coalesce allowed reads
per policy revision while recording every denial) after
`workspaces/0149_collections_state`, using only typed Reinhardt operations.

`workspaces/0151_app_aidash_data_row_level_security` enables and forces the
`tenant_isolation` row-level security policy (`FOR ALL TO PUBLIC`, scoped by
`public.aidash_deployment_scope()` or `tenant = public.aidash_scope_tenant()`)
on all three tables. Reinhardt has no typed operation for PostgreSQL
row-level security policies, so the forward and reverse DDL live in SQL assets
under `workspaces/sql/`. `workspaces/0152_app_aidash_data_state` registers ORM
migration state for the three tables (including the `app_run_reads_run_fkey`
relation) without issuing DDL.

For #1655, `workspaces/0147_collections` adds the five versioned collection
tables (`collections`, `collection_rules`, `collection_records`,
`collection_record_versions` and `collection_unique_values`) after
`workspaces/0144_thread_card_relation`, extends `duty_triggers` with nullable
`collection_name` and `filter_json` plus a partial `data_change` lookup
index, and updates `duty_triggers_kind_check` and `duty_events_source_check`
to admit `data_change`. It uses only typed Reinhardt operations.

`workspaces/0148_collections_row_level_security` enables and forces the
`tenant_isolation` row-level security policy (`FOR ALL TO PUBLIC`, scoped by
`public.aidash_deployment_scope()` or `tenant = public.aidash_scope_tenant()`)
on all five collection tables. Reinhardt has no typed operation for PostgreSQL
row-level security policies, so the forward and reverse DDL live in SQL assets
under `workspaces/sql/`. `workspaces/0149_collections_state` registers ORM
migration state for the five tables and the two new `duty_triggers` columns
without issuing DDL.

`registry/0130_collection_tools` backs up and replaces
`public.aidash_descriptor_is_valid(jsonb)` after
`registry/0129_queue_resume_tool` to allow the four
`core.collections@1` built-in operations (`collection_create`,
`collection_rule_set`, `record_query` and `record_write`, with matching
`default_alias`) and reject those operation names under other providers.
Reinhardt has no typed operation for PostgreSQL function bodies, so the
forward and reverse DDL live in SQL assets under `registry/sql/`. The reverse
migration switches to `aidash.scope = 'deployment'` to scan all Tenants and
refuses reversal (SQLSTATE `55000`) while any registered tool declares
`core.collections@1` or one of those four operations.

For #1849, `registry/0129_queue_resume_tool` extends the PostgreSQL descriptor
validator after `registry/0129_internal_preinstalled_tools`.
The registered `queue_resume` operation uses the Conductor provider and the
existing task plan read contract. Reinhardt has no typed operation for
PostgreSQL function bodies. The reverse migration checks every Tenant and
refuses to remove the validator while any registered tool uses the operation.

For #2075 (ADR 0253), `registry/0133_conductor_decision_tools` extends the same
validator after `registry/0132_accepted_inputs_query_policy` to admit
the Conductor's `taint_confirm`, `taint_waive` and `pilot_decide`. Reinhardt has
no typed operation for PostgreSQL function bodies. The reverse migration checks
every Tenant and refuses while any registered tool uses one of them.

`execution/0310_merge_placement_and_journals` joins the placement and cache
history with Context Journals. `knowledge/0082_merge_drive_and_tenant_dreaming`
joins Drive index staging with Tenant Dreaming. Both preserve the migration
identifiers on each branch and make no schema or data changes.

For #1969, `registry/0129_internal_preinstalled_tools` extends the Registry
descriptor validator to admit Internal Preinstalled Memory operations.
Reinhardt has no typed operation for PostgreSQL function bodies. Reversal
refuses to invalidate registered descriptors across Tenants.

For #1673, `execution/0305_event_publication` prepares the optional event
buffer on the writing PostgreSQL connection. Reinhardt has no DDL for a
session-local table with `ON COMMIT DELETE ROWS` or its trigger functions.
The server role needs temporary table privileges. The shared event table,
identity and foreign keys stay intact. Drain staged writers and close their
pooled sessions before reversal so no temporary trigger depends on the
function being removed. Legacy writers use the existing placement rule.
The event-specific guard checks the same atomic gate for both tables with a
fixed search path. It permits Egress to publish with its existing event grants
while keeping the gate inaccessible. The key guard covers the Worker's
read-only Node directory. Neither guard resolves caller-provided relations.

Before applying `execution/0306_upload_transfer_leases`, stop all upload
writers and collectors across Cells. Drain pending writes and upgrade both
roles together. An older collector can remove a digest still in use by a
transfer. For rollback, stop new writes, reconcile uncertain outcomes and
let a compatible collector finish or reclaim every transfer, including
expired ones. Drain legacy intents before stopping that collector. Never
delete reservations by hand. The migration uses PostgreSQL DDL for a
column comment and a rollback-only check, which have no typed Reinhardt
equivalents. The check runs under the table lock before any columns drop.
If it fails, keep the current schema and complete recovery with a
transfer-aware version.

For #1267, `knowledge/0075_embedding_attempts` records an embedding dispatch
before a provider can charge for it. `0076_embedding_attempts_state` supplies
the model state. The physical migration uses PostgreSQL DDL for forced row
security and a transactional downgrade check. Reinhardt does not express
those operations. Declining a retry ends the request. It cannot prove that
the earlier dispatch was free or that its reply will never arrive.

Stop every old indexing process, including combined servers, **before**
migrating any Cell. Check each Cell's migration ledger before restarting
workers. Keep the binary and its migration tree together. An older image
cannot start on this history. Downgrade refuses to discard unresolved heads,
including decisions awaiting dispatch. Recover with a compatible image and
preserve the attempt ledger. See the [operator steps](../README.md#rolling-out-embedding-retry-consent).

For #1606, `registry/0126_queue_wave_read` extends the PostgreSQL descriptor
validator after `registry/0125_playbook_definition_lock`. The registered
`queue_wave_read` operation uses the Conductor provider and the existing
task plan read contract. The two recipient operations are intrinsic.
Reinhardt has no typed operation for PostgreSQL function bodies. The reverse
migration checks every Tenant and refuses to remove the validator while
any registered tool uses the operation.

For #2098, `registry/0134_request_reply` extends the same validator after
`registry/0128_merge_topology_and_external_agent_descriptor`. Conductor
0.1.17 answers Conductor Requests with `request_reply` (ADR 0240), a
Conductor provider operation with the task plan read's descriptor shape;
without it every Tenant creation fails the `registry_tool_config` check. The
reverse migration checks every Tenant and refuses while any registered tool
declares `request_reply`.

For #2016, `registry/0135_extraction_claims` adds `claim_id` to
`agent_knowledge_extractions`. The ID names one claim of a Reference Document
extraction, so a worker can tell its own claim from a later one after a lapse,
a cancellation or a lost COMMIT reply (ADR 0233, section 4). A typed operation
adds the nullable column; there is no backfill.

For #1289, `execution/0296_tenant_references` and
`workspaces/0141_tenant_references` add direct foreign keys to `tenants(name)`
for Task capacity waits, Task Layer sources, Duty plan waits, Task Plan node
stops, and Task Plan revisions. PostgreSQL validates existing rows. Reversal
removes only these five constraints. The External Agent exchanges key comes from
develop's `execution/0247_external_agent_exchange_tenant`.

For #1428, `workspaces/0095_drop_unreadable_topologies` sets `threads.topology`
to NULL where a Work Queue lacks `completion_criteria`, which #1403 made
required. Those documents no longer read, and the Work Queue evaluation failed
on them every pass. Nothing is deployed, so they are dropped rather than given a
guessed criterion. Reinhardt Query has no JSON path predicate, so the backfill
is SQL, and it cannot be reversed.

For #1403, `workspaces/0094_task_work_queue_item` adds the nullable
`tasks.work_queue_item_task_id` with a partial index: the Work Queue item's Task
points at itself and every Task a Run in its tree creates inherits it.
`execution/0253_inference_attempt_throttle` adds `throttle_status`,
`retry_after_ms` and `throttled_at` to `inference_attempts`, so a Work Queue can
count accepted responses and Throttles per item Task tree. Both are
database-only, like `tasks.duty_id`: no ORM model maps the columns and the
writers use Reinhardt Query. They use only Reinhardt operations.

For #1273, `workspaces/0077_nested_threads` links a nested Thread to its Card.
A Reinhardt Query backfill attaches existing Conductor-created Subnodes to the
Card of their creator Task. PostgreSQL triggers copy the owner and visibility
at creation and propagate later visibility, archive and deletion changes.
The `execution/0210_conducted_members` check permits a missing leader only for
a Conductor-created team. Membership identifies an exact Agent version.

For #1272, `identity/0131_thread_card_defaults` stores the Node counter and
readership default, and the Tenant's archive retention. In
`workspaces/0074_conducted_threads`, Reinhardt Query ranks historical Threads
by creation time and UUID within each Node. A temporary table with a primary
key holds these ranks during the backfill. PostgreSQL's temporary
`CREATE TABLE AS ... ON COMMIT DROP` and row triggers require SQL assets.
The insert trigger allocates a Card number under the Node row lock. Task
triggers serialize conducted writes and close the Thread when its Root Task
ends. `workspaces/0075_thread_card_number_index` enforces uniqueness.

`identity/0132_conductor_model` stores the Tenant's default Task Model and
permits a requester-only subject chain on a conducted Root Task and its work
origins. `workspaces/0076_thread_topology` stores the team's document and
revision. `execution/0209_reopen_judge` admits the continuation judgment as a
Model Call. `registry/0105_conductor_tools` extends the PostgreSQL descriptor
validator with the four Conductor operations. Defining a validation function
requires SQL DDL. Reversal is refused while their descriptors are in use.

For #1274, `registry/0106_saved_topologies` admits approved Topology versions
and the Conductor's search operation. PostgreSQL requires SQL DDL to replace
the descriptor function and the active-kind check with its historical rows
exempt from validation. `registry/0107_saved_topology_state` records the ORM
enum. `workspaces/0078_saved_topology` pins the choice on a conducted Thread.
`workspaces/0079_duty_topology` adds the Duty's version reference and
`workspaces/0080_duty_team_choice` allows a Duty with a saved Topology to omit
the legacy Agent columns. Existing Duty rows keep their pinned Agent version,
which the host uses to build their one-Agent team on each invocation.
`workspaces/0084_duty_scratch_space` adds the named Scratch Space a Duty's
Tasks work in (#1274, #724). Null, as on every existing row, keeps them in the
Node's default space. No foreign key: a deleted named space keeps its row.
`execution/0246_model_relations`, `identity/0131_model_relations`,
`knowledge/0073_model_relations`, `marketplace/0012_model_relations`,
`workspaces/0075_model_relations` and Enterprise `billing/0007_model_relations`
record existing PostgreSQL foreign keys in Reinhardt's model state.
The Workspace snapshot also records `ON UPDATE RESTRICT` for the Scratch
Space keys on Threads and Conversations. All six migrations are state-only.
The [ORM guide](../instructions/ORM_GUIDANCE.md) covers the columns that
must stay scalar.

`execution/0244_external_agent_sign_in` (after `0243_external_agent_history_state`) adds `EXTERNAL_AGENT_SIGN_IN` to `human_requests_kind_check` for External Agent OAuth loopback-relay sign-in (ADR 0187). `execution/0245_external_agent_sign_in_state` records the matching `HumanRequestKind` model state.

For #1497 and #1499, `marketplace/0012_playbook_recalls` adds the
Deployment-owned, append-only Playbook Recall ledger; `workspaces/0098_duty_playbook_halt`
admits the `playbook_unusable` Duty halt; and `registry/0121_playbook_tools`
admits the Conductor's `playbook_search` and `playbook_read` operations while
keeping the pinned 0.1.4 `topology_search`.

For #1498, `registry/0123_playbook_draft_tool` follows both
`registry/0121_playbook_tools` and `registry/0122_model_image_cap`. It admits
`playbook_draft` in the PostgreSQL descriptor validator. Replacing the function
requires SQL DDL. Reversal is refused while the operation is registered.

For #1663, `registry/0125_playbook_definition_lock` updates the lock function
from `execution/0285_gateway_row_locks` to recognize the Registry kind created
by `registry/0119_playbooks`. PostgreSQL preserves the function's owner and
grants across `CREATE OR REPLACE FUNCTION`. Reversal restores the old predicate.

For #1497, `registry/0119_playbooks` renames the Registry kind `topology` to
`playbook` and rewrites every saved Topology definition as a one-Task Playbook
(Task `main`, each Participant a filled seat, no Work Queue source and no
person-owned ceiling); `registry/0120_playbooks_state` records the ORM enum.
`workspaces/0097_playbooks` renames `threads.saved_topology` to
`threads.playbooks` and rewrites a one-reference row as
`{"use":"as_written","items":[the reference]}`, keeping the Tenant
Configurator's fixed value, and renames `duties.saved_topology` to
`duties.playbook`. Both migrations open Deployment Scope to reach every Tenant.
The `migrationseeds` command renders the forward and reverse updates with
Reinhardt Query. Registry conversion uses a transaction-local PostgreSQL
function for ordered JSONB array aggregation with `WITH ORDINALITY`, which
the builder cannot express. The migration drops the function after the update.
Rollback refuses while a Playbook has several Tasks, an Open Seat or a seat a Topology cannot express,
and while a Thread records an adapted or several-reference choice.

`execution/0242_external_agent_history` (after `0241_generation_actual_usage_state`) adds `external_agent_exchanges` for
External Agent records captured via ACP. A composite foreign key keeps each
exchange with its Run and cascades on Run deletion. The idempotency constraint
allows one report per exchange ID within a Run. The forced Tenant policy uses
a SQL asset because Reinhardt cannot express PostgreSQL row-level policies.
`execution/0243_external_agent_history_state` records the ORM model.

`knowledge/0062_thread_index_fallback` (after `knowledge/0061_keyless_openai_compatible`)
adds `thread_index_fallback` to `memory_model_attempts` (#1132). The first
required model attempt at each ordinal records whether optional Thread index
search fell back to keywords, including after a successful embedding.
Existing attempts default to `false` and keep their previous replay behavior.

`knowledge/0060_engine_job_error_detail` (after `knowledge/0059_threads_state`)
adds two columns to `memory_engine_jobs` (#1163): the nullable `text`
`last_error_detail`, the error text that ended the last attempt (at most 512
bytes, beside the fixed `last_error` code), and `dropped_facts` (`integer NOT
NULL DEFAULT 0`), the extracted facts a completed job dropped because they could
not be admitted. It uses only Reinhardt operations.

`federation/0031_transaction_parts` (after `federation/0030_threads`) adds the
`text NOT NULL` column `seed` to `atomic_coordinators`: the coordinator's
per-transaction secret that seals every participant's part (ADR 0151, #1107).
It first discards every atomic transaction journal (`atomic_*` rows, and the
gate's transaction), because the former journals hold whole manifests and no
seed. Aidash is undeployed, and new cross-Deployment submissions were refused
while that shape was current. Changing rows has no Reinhardt operation, so the
gate update and the deletes are Reinhardt Query output from
`federation::services::transaction_journal_reset`, checked by
`migrationseeds`; they are irreversible. `0032_transaction_parts_state`
records the model state.

`federation/0028_run_only_tool_answers` (after `federation/0027_federation_tool_lists_state`)
adds the nullable `jsonb` column `run_tool_allowance` to `authorization_remote_admissions` (the
tools the receiving Node's people allowed for one Run only) and `tool_request_additions` to
`authorization_remote_grants` (the tools the Home's people allowed for one Run only), each a
Federation tool list of ADR 0139 (#989); NULL means none. It uses only Reinhardt operations.
`0029_run_only_tool_answers_state` records the model state.

`federation/0026_federation_tool_lists` (after `federation/0025_federation_token_ids_state`)
adds `tool_request` and `tool_allowance` (nullable `jsonb`; NULL means the default list) and
`tool_block` (`jsonb NOT NULL DEFAULT '[]'`) to `node_registrations` and
`node_registration_history`, the Federation Tool Request, Allowance and Block of ADR 0139 (#989).
It uses only Reinhardt operations. `0027_federation_tool_lists_state` records the model state.

`federation/0024_federation_token_ids` (after
`federation/0023_delegation_unused_columns_state`) creates the Tenant-owned
`federation_token_ids` table, which records the `jti` of every Federation token a
receiving Node in another Tenant verified until `exp` plus 30 seconds (ADR 0064,
#989). Its row-level policy is a SQL asset because Reinhardt migrations cannot
express policies. `0025_federation_token_ids_state` records the model state.

`federation/0022_delegation_unused_columns` (after
`federation/0021_node_preview_origin_merge`) drops the `delegations_retry` index
and the `binding_snapshot`, `human_requests`, `next_attempt_at` and `delivered`
columns of `delegations`, which nothing writes or reads since outbound delivery
and the foreign Agent closure import were removed (#373). A delegation row now
records only the agent version that runs a locally delegated Task.
`0023_delegation_unused_columns_state` records the model state. Both use typed
operations; the reverse restores the columns empty.

`identity/0068_decision_coalescing` adds `run_id`, `remote_grant_id` and
`coalesced` to `authorization_decisions`. Existing rows name neither and stay as
they are. `identity/0069_decision_coalescing_indexes` is database-only and adds
the partial unique indexes that keep one coalesced allow per Run or Remote Grant,
subject, action, resource and policy revision (ADR 0116). Both use typed
operations.

`execution/0120_event_waits` (after `execution/0119_egress_request_times`) requests Run activation in the transaction that
finishes an operation or changes an owned Task to a terminal or blocked state.
PostgreSQL trigger functions require SQL assets because
Reinhardt migrations cannot express their bodies.

`execution/0113_content_object_references` is a destructive undeployed
content-store cutover. It discards UUID-backed objects, resets existing Working
Area manifests, deletes Thread Attachment rows whose original or WAV object ID
is set, and deletes `reference`, `transfer_in`, `transfer_out`, `collaboration`,
and `cleanup` core records that can name those objects. Inline-only attachments
and unrelated records remain. Its owner-only SQL asset opens Deployment Scope
before writing Tenant rows. The reverse restores the legacy schema and clears
rows naming content-store objects; it cannot restore discarded bytes. Restore a
pre-cutover backup to recover data.

`registry/0057_embedding_inputs` through `0059_reference_image_byte_state`
add image retrieval inputs, private reference images, model state and Tenant
policies after `0056_attachment_tools`. `execution/0092_reference_embedding_usage`
and `0093_reference_embedding_usage_state` record reference embedding usage after
`0091_bounded_read_indexes`.

`execution/0109_scope_egress` (after `0108_node_preview_merge`) adds Node-owned scope state, per-day counters,
connection metadata and stop events. Its composite references bind every child
to the same Tenant, Node and scope, and Node deletion cascades through them.
`0110` applies forced Tenant row policies; Reinhardt cannot express those
policies as schema operations, so the migration uses SQL assets. `0111` records
the corresponding model state.

`execution/0162_scope_host_debits` records a Host reservation ID and its debit
parameters alongside each committed charge. Existing daily counters need no
backfill. Receipts follow their scope through Node and Tenant purge. Forced
Tenant row security uses SQL assets because Reinhardt cannot express policies.
`execution/0163_scope_host_debit_state` registers the receipt model state.
`execution/0166_scope_connection_debits` replaces the receipts with two
cumulative counters on each connection, adds External service request
checkpoints, and creates Tenant-owned daily usage facts. Stop old gateway
instances before applying it so their reservations settle under the old schema.
Reversal recreates the empty receipt table and restores its database-only
constraints, index, and forced Tenant policy. Reinhardt cannot express the
row-level policy, so the migration uses SQL assets.
Execution migrations 0170 and 0171 admit Setting Requests and track their enum state.
`execution/0172_artifact_file_retention` lets a file-reference Artifact hold its
exact File version. Its deletion trigger uses a SQL asset because Reinhardt
cannot express triggers. Rollback requires releasing all Artifact holds first.

`execution/0188_goal_judge_calls` (after `execution/0187_plugin_data_file_count`)
through `0191_authorization_read_model_state`
add Goal judgment and Outside Versions and retire the Completion Gate. The
Goal registry validator runs after Registry pruning at `registry/0102`;
`identity/0130_goal_judge_model` follows the Tenant embedding settings at
`identity/0129`.

`execution/0192_node_drives` through `0196_drive_tool_contract` add Node Drives,
versioned manifests, trash, resumable uploads, publication jobs and read
dependencies. The migration backfills Drive ownership for existing Nodes,
and the Node insert trigger creates a Drive for each new Node. `knowledge/0065_drive_index`
(after `knowledge/0064_memory_read_source_lifetime`) and
`0066_drive_index_state` add the Drive index and its model state. SQL assets
define the Node trigger, forced Tenant row policies and PostgreSQL validators
because Reinhardt has no typed operations for them. Reversing the tool
contract requires removing persisted Drive tool definitions and Agent
configurations that remove the `drive_search` default.

`knowledge/0077_drive_index_staging` and `0078_drive_index_staging_state`
follow the paid embedding ledger. The private build owns pinned inputs
and their passage batches through cascading Tenant-scoped foreign keys.
The three pairs of SQL assets implement forced PostgreSQL row security,
which Reinhardt cannot express. Existing published passages and requests
stay in their original tables. Drain old workers before migration and
keep the new ledger and staging tables together during recovery.

`execution/0197_unorder_runs` through `0201_retire_area_holds` follow the Drive
tool contract at `0196`. They retire the Working Area queue and file manifests
while retaining the fileless execution scopes. `workspaces/0071_node_scratch_spaces`
through `0073_thread_scratch_wipes` follow Completion Messages at `0070` and
replace the former Scratch Space allocation with shared default and named
Node Scratch Spaces.

`execution/0204_drive_copy_contract` (after `0203_tus_upload_model_state`, #1168)
extends the PostgreSQL descriptor and Agent default validators for the
`drive_copy` operation of `core.drives@1`, which writes one Drive file into the
Run's Scratch Space as `attachment_copy` writes an attachment. Function bodies
have no typed Reinhardt operation, so they are SQL assets. Reversal refuses
while a definition uses `drive_copy` or an Agent removes its default.

`registry/0103_reference_document_texts` and `0104_reference_document_text_state`
(after `registry/0102_thread_target_kind_state`, #624 and #1168) add
`agent_knowledge_texts`, which holds each Reference Document's extracted text
apart from its `agent_knowledge` record, so a Run that sends only the table of
contents never reads it. Rows cascade with their knowledge row, and their size
and digest are checked against the bytes. The forced Tenant row policy is a SQL
asset because Reinhardt has no row policy operation (reinhardt-web#6770).
The same migrations add `agent_knowledge_extractions`, one row per Reference
Document sent as an upload (#1168): the `reference_document` object keeping its
original, the state of its extraction (`extracting`, `ready`, `failed`,
`cancelled`), how many times in a row it waited and when it is tried again, why it
waits or failed, and what it found. Object reclamation removes a
`reference_document` object no row names.

`registry/0056_attachment_tools` (after `registry/0055_remove_structured_harness_contracts`) extends the existing PostgreSQL descriptor
and Agent default validators for the built-in `attachment_copy` operation.
The function bodies use SQL assets because Reinhardt has no typed operation
for replacing PostgreSQL functions. Reversal refuses while definitions or Run
snapshots still use the new operation.
`registry/0054_remove_agent_cluster` removes the obsolete Agent config key from Registry definitions, Agent drafts and registration requests, then removes it from the Agent contract. `execution/0089_remove_agent_cluster` removes it from Generation policy templates and request definitions. PostgreSQL JSON updates and function replacement use SQL assets because Reinhardt migrations cannot express these transformations. Both are irreversible. Each owner-only atomic migration establishes Deployment Scope before its first row access because the native migration executor does not open scoped application transactions. The registry update temporarily disables the Marketplace writer fence within its transaction, retaining its other validation and reference triggers. Installed Registry copies change while immutable Marketplace versions and revisions stay untouched: old Marketplace versions must be republished and old installation revisions may no longer match. Run and Federation snapshots are unchanged; Runs using old snapshots fail and need cancellation. Surviving Run constraints and triggers do not call the Agent validator, so cancellation updates do not revalidate the retained snapshots. Catalog Approvals and Federation pins covering changed definitions need renewing.

`execution/0081_lease_recoveries` updates the physical `runs.pending` default,
and replaces the activation trigger function. PostgreSQL function replacement
is a SQL exception that Reinhardt cannot express. The server decodes the
former Lease Recovery flag of existing Runs, so the migration writes no Run
rows; rollback does not rewrite stored counters for older binaries.

Issue #296 adds write-only Tenant Secrets in `identity/0036` through `0038`
and durable operation egress budgets and audits in `execution/0046` through
`0048`. Their forced Tenant row policies use the existing policy renderer.
`registry/0042_external_services` extends both Registry kind checks and the
HTTP/MCP and Agent Binding contracts; `0043` records the ORM enum state. Kind
constraints use typed Reinhardt operations. PostgreSQL function replacements
remain SQL DDL assets because Reinhardt has no function-body operation. The
reverse restores the previous Tool and Agent contracts; remove External
service definitions and bindings before reversing the kind constraints.

`identity/0041_catalog_restriction` adds a nullable `restriction` jsonb column
to `authorization_catalog` and to its append-only history (ADR 0029, ADR 0095).
The column names subjects and Assignable Groups that may use one exact version
on one Node; NULL keeps the pre-existing meaning, everyone the Tenant's policy
allows, so every existing approval and history row migrates as unrestricted.
The columns are typed `AddColumn` operations, so the model state follows the
physical migration and no state-only checkpoint is needed.

`identity/0042_catalog_approval_requests` creates the Tenant-owned request
table for ADR 0096, its `0043` row policy and its `0044` state-only snapshot.
The physical table has a partial unique index keeping at most one open request
per requester, root and Node, and a check that only a declined request carries
a decline reason. The policy asset follows the standard Tenant template; the
state snapshot carries the columns without the physical checks and index.

Reinhardt is the sole migration owner. The source files are grouped under the
labels `identity`, `registry`, `workspaces`, `execution`, `federation`, `knowledge`,
`marketplace`, and `operations`; these are modules in `aidash-server`, not separate
Cargo packages.

## Community and Enterprise migrations

This directory holds the Community build's apps. The Enterprise build adds its
own apps' migrations under `enterprise/server/migrations/` (ADR 0032), such as
`gcip/0001_admissions`. Enterprise tables may reference Community tables;
Community tables never reference Enterprise ones, and the Community schema has
no Enterprise table. The `Build` descriptor names each build's extra apps and
their migration roots relative to `core.base_dir`, so the Enterprise image
places them at `/app/enterprise/server/migrations` beside
`/app/server/migrations`. `require_current` reads every root. Reinhardt's
`migrate` and `makemigrations` read one directory and keep SQL assets inside
it, so `aidash migrate` stages a copy of every root's apps when a build has
more than one. `enterprise/server/tests/migrations.rs` runs
`makemigrations --check` over the same union.

`makemigrations` writes into the directory it reads, so a new Enterprise
migration is generated in a staged project and copied back: copy every app
directory of both roots into `<project>/migrations`, copy
`enterprise/server/src/bin/manage.rs` to `<project>/src/bin/`, give it settings
with `[deployment] offering = "cloud"`, run the Enterprise `manage
makemigrations <app> --state-source files` from `<project>`, and move the new
file into `enterprise/server/migrations/<app>/`.

## Supported databases

The initial migration accepts an empty PostgreSQL database. A database already
initialized by this native history supports normal replay and subsequent native
migrations. Existing SeaORM databases and experimental migration-branch databases
are not adopted or reset. Unknown records and applied migrations with missing
dependencies cause startup to stop.

The baseline preserves the schema at Aidash revision
`d1201622a4110a5d4fb908a15025752f9cae10d2`, including the typed Run state changes
from PR #100. The [original migration sources](https://github.com/kent8192/aidash/tree/d1201622a4110a5d4fb908a15025752f9cae10d2/migration)
remain available at that immutable Git revision; the old migration crate and
monolithic Rust source are removed from this workspace. Those 54 legacy migrations
are consolidated by object ownership and phase in the native app history. The
native migration files are the authoritative schema and identity source; no
second manifest translates or imports the old migration ledger.

The merged `develop/0.1.0` revision
`d75d1c0453a6e8bd267e428cf2303dd7c6ff8639` adds legacy migration 55,
[`m20261002_000000_desktop_sessions`](https://github.com/kent8192/aidash/blob/d75d1c0453a6e8bd267e428cf2303dd7c6ff8639/migration/src/m20261002_000000_desktop_sessions.rs).
Its two desktop tables and three session columns are recorded in
`identity/0009_desktop_sessions`, generated with the real Reinhardt
`makemigrations` command as a state-only snapshot. At the pinned revision, generic
byte-vector metadata emits PostgreSQL `BINARY`, and the ORM macro rejects an
explicit `bytea` field annotation; see
[#6637](https://github.com/kent8192/reinhardt-web/issues/6637).
`identity/0008_desktop_schema` applies the matching physical schema with
native typed `FieldType::Bytea` columns, original column order, named unique key,
cascading session references, and two lookup indexes. This follows the baseline's
existing state/database split and remains one graph and one ledger. The physical
migration precedes its state snapshot. File-state replay excludes database-only
operations from logical model reconstruction while retaining their dependencies;
the pinned revision incorporates
[#6638](https://github.com/kent8192/reinhardt-web/issues/6638). The final snapshot
records the registered model metadata. These migrations extend the original table definitions and preserve their SQL
assets. The environment migration additionally records conditional extension
ownership before this new native history is published. The complete native graph contains 58
records and describes 119 models.

The original baseline has 36 migrations for physical schema creation and eight
`0007_model_state` snapshots. The desktop addition brings this to 37 physical
migrations and nine state snapshots. The physical graph orders functions,
tables, keys/indexes, references, seed data, and triggers across app boundaries.
The original eight snapshots describe 115 ORM models; the desktop snapshot adds
two models. These are **state-only**: they do not recreate tables or replace
procedural constraints.

Physical table definitions, named primary/unique/foreign keys, CHECK constraints,
generated columns, named ordinary/expression/partial indexes, and column defaults
use `reinhardt::db::migrations::Operation`. SQL expressions in CHECKs,
defaults, index predicates, and generated-column metadata are expression bodies;
whole supported CREATE/ALTER statements must not be passed to `RunSQL`.

Historical DDL assets live in each app's `sql/forward/` directory and are loaded
with `include_str!` into `Operation::RunSQL`: procedural functions/triggers/DO
blocks, the frozen sequence and ALWAYS identity definitions, transaction-local
session settings and extension ownership markers. Every
physical migration sets `search_path` to `public, pg_catalog` locally because the
pinned typed operations accept unqualified names; this preserves the frozen
public schema even with a custom connection search path.
Corresponding reverse SQL assets live in `sql/backward/` and are included in
`RunSQL.reverse_sql`. Independent function/trigger definitions in one migration
share a single SQL asset and operation; sequence/table dependency boundaries remain
ordered. Independent sequences are created together before their tables; column
defaults are part of typed table definitions, and ownership/identity configuration
is grouped after the tables. This retains the baseline's original column and
sequence reversal order. Reverse scripts drop triggers/functions in reverse order,
remove identity configuration, detach/drop explicit sequences, and delete only
baseline seed rows.
Transaction-local settings have no persistent inverse; their backward files use
an explicit no-op DO block. The initial native migration creates `pg_trgm`
using a conditional procedural operation with an explicit ownership marker. An
administrator may provision this extension in an empty database before the
application migrates using its scoped role. Reversal preserves borrowed
extensions and drops only extensions created by this history.
A final context operation sets the public search path before typed reverse operations run.

The conversation Scratch Space backfill is generated with Reinhardt Query by `workspaces::services::migration_backfill`. The `migrationseeds` command checks its forward and reverse assets for drift. It assigns each pre-existing conversation a dedicated space with the conversation creator and default settings.

The two baseline seed mutations and their inverses are built with Reinhardt Query
in the owning federation and marketplace apps. `manage migrationseeds --check`
compares their rendered PostgreSQL statements with the four canonical SQL assets.
`manage migrationseeds --write` regenerates the registered seed and backfill assets without reading
runtime credentials or opening a database. Regeneration is for an **unapplied**
history; never rewrite an applied migration. The native filesystem source parses
static Rust syntax without executing arbitrary function calls, so these generated
assets remain literal `include_str!` payloads in the native graph. This is
materialized Query output, not a handwritten DML exception or a second migration
engine. The forward seed assets also set the transaction-local search path or deployment scope where needed. Regression checks load the exact generated SQL through
`FilesystemSource` and verify both initial gate values after migration and after
complete reversal/reapplication.

`execution/0090_run_created_at` also materializes its Run backfill through
`migrationseeds`: it enters Deployment Scope and copies each existing Run's
`updated_at` into its new `created_at` as an approximation. Later Runs receive
their creation time when inserted; `execution/0091_bounded_read_indexes` sets
the physical insert default and creates the ordered, state-filtered indexes.

Reinhardt Query already provides builders for several of these statements; the
remaining gap is their integration into migration operations and filesystem
source loading. Retain the procedural constraints, lease fences, and visibility
barriers when changing a model.

Migration sources and SQL assets use LF line endings. Do not embed NEL, LS, PS,
vertical tab, form feed, or carriage return characters. PostgreSQL escape string
literals preserve the existing Unicode whitespace set in nonblank CHECKs
without putting special line terminators in source files.

The native `FilesystemSource` and `FilesystemRepository` resolve literal
`include_str!` references within confined sibling SQL assets. Execution,
inspection, file-state reconstruction and nonempty `makemigrations` writes read
the original app history directly. Repository reads and save-time duplicate
checks carry the same SQL asset context through source validation and metadata
extraction; the pinned revision incorporates
[#6636](https://github.com/kent8192/reinhardt-web/issues/6636).

For the one-time generation of `0009_desktop_sessions`, the native
`FilesystemSource` loaded all 44 existing records and the native
`FilesystemRepository::render` wrote disposable copies with resolved SQL literals.
The real `manage makemigrations identity --state-source files --name desktop_sessions`
then generated the new file against that temporary directory. Only the new file
was copied into canonical history; all original files retained their SHA256 hashes.
There is no second persisted history or migration engine. New migrations use the
canonical history directly; the temporary resolved-copy generation procedure is
no longer needed. The CLI regression copies the complete history, introduces one
logical field difference, and verifies a nonempty save, unchanged input assets,
the expected dependency, and a subsequent `--dry-run --check` with no changes.

The pinned revision `a068ecbdc03ff01653f80c9c4ab36e15a27f2bd7` includes SQL asset
loading [#6505](https://github.com/kent8192/reinhardt-web/issues/6505) and native
PostgreSQL sequence/identity operations
[#6506](https://github.com/kent8192/reinhardt-web/issues/6506), column-default
restoration, and typed extension reversal
[#6516](https://github.com/kent8192/reinhardt-web/issues/6516). The physical baseline preserves the legacy schema. Its environment migration
creates and comments `pg_trgm` only when absent. A preprovisioned extension
retains its owner and comment; reversal drops only an extension carrying this
history's ownership marker. This conditional ownership lifecycle is procedural
DDL because native `CreateExtension { if_not_exists: true }` intentionally cannot
reverse an extension whose ownership is unknown. Subsequent applied migrations must not be
rewritten. New sequence/identity changes should use the native
operations and declare their model metadata; they must not rewrite applied SQL
assets. New extension migrations may use native reversal only with explicit
migration ownership (`if_not_exists: false`); conditional creation cannot establish
ownership for automatic rollback. First-class procedural, session, and seed
operations remain tracked in
[#6507](https://github.com/kent8192/reinhardt-web/issues/6507).
Cross-app reverse planning uses the native command implementation from
[#6515](https://github.com/kent8192/reinhardt-web/issues/6515).

## Commands

From the repository root, apply or inspect the native history:

```sh
cargo run --locked -p aidash-server --bin manage -- migrate
cargo run --locked -p aidash-server --bin manage -- migrate --plan
cargo run --locked -p aidash-server --bin manage -- showmigrations
cargo run --locked -p aidash-server --bin manage -- migrationseeds --check
(cd server && cargo run --locked --bin manage -- makemigrations --state-source files)
(cd server && cargo run --locked --bin manage -- makemigrations --state-source files --dry-run --check)
```

Both migration entry points use the same graph and transaction-scoped advisory
lock `71003203` for the complete run. Initialization cannot use `--fake` or
`--fake-initial`. Run `migrate` as the `aidash_owner` login; it then leaves the
`reinhardt_migrations` ledger read-only to every other role. The compatibility
`serve`, `server`, and `worker` commands never apply the graph: logged in as
`aidash_server`, they read the ledger and refuse to start while any migration is
pending, so a new or upgraded database needs a separate `migrate` run first.

The physical baseline is reversible. Reinhardt's native command expands applied
dependents across app labels, orders them through the complete dependency graph,
and uses its native executor to reverse each migration atomically.
`manage migrate operations zero` reverses the complete baseline, including model
state, functions, triggers, schema objects, seed data, and migration-owned
extension creation. An administrator-provisioned extension is retained, including
when migrations run under a database-scoped role.
Applying the baseline again recreates an empty schema. Partial app targets use
the same dependency graph. `--fake` baseline reversal remains prohibited because
it would remove ledger records while retaining physical objects. `--plan` and
`sqlmigrate --backwards` remain available for inspection. Existing SeaORM history
still cannot be adopted by this native ledger.

For an intentional model change, run `manage makemigrations --state-source files`
from `server/`, where the native command requires `src/bin/manage.rs`. Pass
`--migration-dir /absolute/path/to/migrations` when selecting a different history. Inspect
the generated app migration, and retain any procedural DDL required by the business
invariants. Use one history throughout; do not run the retired SeaORM migrator.
`temporary-db` requires a PostgreSQL image that provides the `vector` extension alongside `pg_trgm`.

## Tenancy scope settings

Every transaction the server opens carries one tenancy scope (#223, #263),
written right after `BEGIN` by `server/src/database/scope.rs` with
`set_config(..., true)`. Row-level policy functions (#264) and the activity
observer read and write the same strings, so this is a contract across
workspaces:

| Setting                 | Value                                                                                          |
| ----------------------- | ---------------------------------------------------------------------------------------------- |
| `aidash.scope`          | `tenant`, `deployment` or `none` (no Tenant)                                                   |
| `aidash.tenant`         | the Tenant name in a `tenant` scope; empty otherwise                                           |
| `application_name`      | `deployment:<label>` in a `deployment` scope, where `<label>` is the reason's kebab-case label |
| `transaction_read_only` | `on` when the Deployment Scope reason only reads                                               |

- A setting that was never written reads as NULL, and one that a returned
  connection's `RESET ALL` cleared reads as the empty string. Treat both as
  unset: a policy function raises when `aidash.scope` is unset or `none`.
- The scope is fixed for the transaction. Only `database/scope.rs` writes
  `aidash.scope` and `aidash.tenant`; a test rejects any other writer, in Rust
  or in migration SQL.
- Every table is classified in `server/src/database/classification.rs` as
  Tenant-owned (enforced) or Deployment-wide. The `startup` test target compares the list with the
  migrated database, so a migration that adds a table classifies it in the same
  change.
- The Enterprise workspace classifies its own tables in
  `enterprise/server/src/classification.rs`, one `table(...)` line each. The
  Enterprise build hands that list to Community through `Extension::tables`, so
  `Build::tables` returns the combined list that purge reads.
  `enterprise/server/tests/classification.rs` runs the same comparison
  (`server/src/database/classification/comparison.rs`) on a database migrated
  with both workspaces' roots, and its failure names the Enterprise file.

## Row-level policies

Every Tenant-owned table that carries a `tenant` column has one forced policy
(#264, ADR 0040). It is `tenant_isolation`, `PERMISSIVE FOR ALL TO PUBLIC`, with
the same `USING` and `WITH CHECK` expression:

```sql
(SELECT public.aidash_deployment_scope()) OR tenant = (SELECT public.aidash_scope_tenant())
```

`FORCE ROW LEVEL SECURITY` binds the owner too, so `aidash_owner`, the server
login and the activity observer all need a scope.

- `identity/0028_tenancy_policy_functions` creates both functions. They are
  `STABLE` plpgsql with `search_path = pg_catalog`. SQL does not promise that
  `OR` short-circuits, so each one is safe in every scope:

  | `aidash.scope`               | `aidash_deployment_scope()` | `aidash_scope_tenant()` |
  | ---------------------------- | --------------------------- | ----------------------- |
  | `tenant`, with a name        | false                       | the Tenant name         |
  | `tenant`, with an empty name | false                       | raises                  |
  | `deployment`                 | true                        | NULL                    |
  | `none`, unset or unknown     | raises                      | raises                  |

  The raise uses SQLSTATE `TS001`. Its detail names the scope state and never a
  Tenant. The server reports it, like a failed `WITH CHECK`, as an internal
  error, because it means a server bug rather than a refused permission.

- `identity/0028_tenancy_policy_functions` also creates `aidash_tenant_purge()`,
  true only in the `tenant-purge` Deployment Scope (`aidash.scope` is
  `deployment` and `application_name` is `deployment:tenant-purge`), which only
  `server/src/database/scope.rs` can write. Purge deletes rows that triggers
  keep from direct changes, so these `RunSQL` functions let that scope through
  and nothing else: `guard_task_dependencies`, `guard_registry_agent_model_refs`,
  `guard_registry_agent_resource_refs` and `guard_registry_memory_role_refs`
  (rows their parents maintain) and `marketplace_immutable`, for `DELETE` only
  (a Tenant's Marketplace revisions go with the Tenant). Each function calls it
  only after its own check, so it never runs where the function is absent.
  Reinhardt cannot express trigger function bodies (ADR 0061).
- A row whose `tenant` is NULL or empty is visible only in a Deployment Scope.
- Each app's `*_row_level_security` migration enables and forces the policy on
  its own tables and depends on the functions migration: `execution/0036`,
  `federation/0010`, `identity/0029`, `knowledge/0033`, `marketplace/0010` and
  `registry/0033` for the tables that carried a `tenant` column before #265, and
  `NNNN_tenant_owned_row_level_security` (`execution/0043`, `federation/0011`,
  `identity/0032`, `knowledge/0034`, `marketplace/0011`, `registry/0037` and
  `workspaces/0009`) for the tables that gained it there. A table created after
  that carries its own policy migration, such as
  `registry/0040_agent_plugin_copies_row_level_security`. The policy asset test
  selects migrations by the `_row_level_security` suffix, and a separate
  migration after the app's first policy migration keeps those files unchanged
  for the branches that already contain them. Reversal drops the policy,
  removes `FORCE`, then disables row security. Reinhardt has no policy operations
  ([#6770](https://github.com/kent8192/reinhardt-web/issues/6770)), so these are
  `RunSQL` assets. `server/src/database/policy.rs` renders them, and a unit test
  fails when an asset differs from its rendering or when the assets and the
  classification name different tables.
- A policy raises only when a statement scans a row. A migration that writes
  Tenant-owned rows after their policy migration would pass on an empty
  database and fail on a Deployment with data, so no migration may do so. A unit
  test scans every migration source, outside function bodies, for such writes.
  Seed Tenant-owned rows from the server inside a scope, or change the table's
  baseline definition.
- A Tenant-owned Enterprise table gets the same policy from an
  `NNNN_row_level_security` migration of its own app. The policy checks
  (`server/src/database/policy/checks.rs`) run on Community's migrations in the
  unit tests and on the Enterprise root in
  `enterprise/server/tests/classification.rs`, where they also refuse a write
  to any Tenant-owned row of either workspace.
- Test fixtures that seed or inspect Tenant-owned rows with plain SQLx use
  `Pool::fixture_driver()`. Its sessions hold the `test-fixture` Deployment
  Scope, and scoped transactions still override it. Only debug builds have it,
  and clippy bans it outside tests.

## The Tenant on every Tenant-owned table

Every Tenant-owned table carries `tenant text NOT NULL` (#265), except
`research_revocations` and `dashboard_administration_history`, whose rows may
address no Tenant. A row without a Tenant is visible only in a Deployment
Scope. The definitions are edited in the
migration that creates each table, because Aidash is undeployed:

- `tenant` references the Tenant root record, `tenants(name)`, through
  `<table>_tenant_root_fkey`. The root record outlives a purge as a tombstone.
  `tenants` is therefore created with the other identity tables in
  `identity/0002_tables` rather than in `identity/0020`: the baseline tables of
  every app precede `identity/0020`, and a reference needs its target first.
- A child keeps its parent's Tenant through a composite key,
  `(tenant, parent_id) -> parent(tenant, id)`. Each parent gains
  `UNIQUE (tenant, <referenced columns>)` named `<table>_tenant_<columns>_key`
  for it. Every reference between two Tenant-owned tables compares `tenant`;
  a test in `server/src/apps/execution/tests/tenancy.rs` fails on one that does
  not. A reference whose parent is on another Node, or has no foreign key,
  carries the local Tenant and the `tenants` reference only.
- A table created by a state-and-database migration (`knowledge/0009`, for
  example) lists these constraints inline, and the following state-only
  migration drops them from the model state again, as it does for the table's
  other references.
- Trigger functions that insert into these tables copy `NEW.tenant`
  (`execution/sql/forward/0001_functions.sql`, `workspaces/sql/forward/0001_functions.sql`).
- `marketplace_requests` is keyed by `(tenant, key)`. `marketplace_consents`
  stays Deployment-wide: a source's owner writes a consent for the redistributor
  that reads it, so it belongs to neither Tenant's scope, as
  `marketplace_audiences` and `marketplace_versions` do not.
- A Node is a Tenant-owned row in `nodes`, keyed by `(tenant, name)`, and the
  Node-owned tables reference `nodes(tenant, name)` with `(tenant, node)`
  (#241). `node_names` is Deployment-wide and its rows are never deleted: it
  keeps a Node name taken after a purge, and it names the Tenant of a receiving
  Node before any Tenant scope opens. `nodes` references it with
  `(name, tenant)`. Both are created in `identity/0002_tables` after `tenants`.
- Node-owned data carries `node` (#241), edited into the migration that creates
  each table: `workspaces.node`, `runs.node`, `generation_requests.node` and
  `authorization_catalog` plus its history, each with `(tenant, node)`
  referencing `nodes(tenant, name)`. `events.node` is the Workspace's Node and
  stays NULL for an event that concerns no Workspace. `authorization_catalog`
  and its history key on `(tenant, node, entry_id, entry_version[, revision])`,
  so one Node's approval never stands for another's. `runs.home_node` and
  `generation_requests.home_node` hold the address of the Home Node; a local
  Run's is its own Node's. `generation_requests.local_task_id` and
  `local_workspace_id` are ordinary columns the application writes for a
  local request and leaves NULL for a foreign one; the `''` sentinel and the
  generated columns are gone. `memory_learning_discovery` is keyed by
  `deployment`, because the learning pass runs once per Deployment.
- A Node Registration is a Tenant-owned row in `federation/node_registrations`,
  keyed by `(tenant, node, source_node)`, with `(tenant, node)` referencing
  `nodes` (#241). The registered Node is an address, and a Node of another
  Deployment pins that Deployment's endpoint, public key and key ID in three
  columns that are all set or all null. `node_registration_history` keeps every
  revision under a sequence, like `authorization_peer_mapping_history`. Both
  tables are purged with the Tenant. They are created in
  `federation/0002_tables` and enforced by `federation/0011`.
- Inserts name `tenant`. Statements built for a Tenant scope write the scope's
  Tenant with `crate::database::scope::tenant()`, a child of a row reads its
  parent's with `tenant_of`, and a writer in a Deployment Scope names the Tenant
  itself.

## Nodes and Federation migrations

Aidash is undeployed, so #241 edits each migration below in place and adds no migration file. Each paragraph names what the edited migration now creates, drops or renames. The bullets above describe the same tables by policy and key.

`identity/0002_tables`, `identity/0003_keys_indexes`, `identity/0004_references` and `identity/0007_model_state` create `node_names` and `nodes` after `tenants`. `authorization_catalog` and its history gain `node`, and their primary keys start with `(tenant, node)`.

`workspaces/0002_tables`, `workspaces/0004_references` and `workspaces/0007_model_state` add `workspaces.node`, which references `nodes(tenant, name)`.

`execution/0002_tables`, `execution/0003_keys_indexes`, `execution/0004_references` and `execution/0007_model_state` add `runs.node`, `generation_requests.node` and `events.node`. `events.node` stays NULL for an event that concerns no Workspace. `events.tenant` becomes NOT NULL, because the `peer.registered` event, the only event without a Tenant, goes with `peers`. The `''` sentinel in `generation_requests.home_node` and its two generated columns are gone. `local_task_id` and `local_workspace_id` are ordinary nullable columns that the application writes. `generation_requests_home_task` is unique on `(home_node, task_id)` for an active foreign request, and `generation_requests_local_task` is unique on `local_task_id`.

`federation/0002_tables`, `federation/0003_keys_indexes`, `federation/0004_references` and `federation/0007_model_state` remove `peers`, `peer_events` and `atomic_peer_trust`, with their foreign keys. They create `node_registrations` and `node_registration_history`, whose sequence is `node_registration_history_sequence_seq`. `authorization_peer_mappings` and its history lose `source_tenant`, gain `node`, and key on `(tenant, node, source_node, source_subject)`. `authorization_remote_admissions` and `authorization_remote_grants` gain `node`.

`federation/sql/forward/0001_functions.sql`, `0002_configuration.sql`, `0002_sequences.sql`, `0006_triggers.sql`, `0011_tenant_owned_row_level_security.sql` and their backward assets replace `peers` with `node_registrations` and `node_registration_history` in the Tenant-owned table list. The `atomic_write_guard` statement trigger moves from `peers` and `peer_events` to the two new tables. The sequence for `node_registration_history` is created, and `0011` enables and forces row-level security on both new tables with the `tenant_isolation` policy.

`identity/sql/forward/0032_tenant_owned_row_level_security.sql` and its backward asset enable and force row-level security on `nodes`. `node_names` has no policy, because it is Deployment-wide.

`knowledge/0018_memory_control_receipts` keys `memory_learning_discovery` on `deployment` in place of `home`, because the learning pass runs once per Deployment.

The forward and backward SQL assets from `registry/0008_provider_descriptors` to `registry/0042_external_services` rename the JSON key `registry_node` to `registry_deployment`. The `aidash://` checks keep their pattern.

## Maintenance cutover

1. Stop new writes and request graceful shutdown of every old server and worker.
   Wait for drain, then back up their database and retain the old binaries.
2. Provision a separate empty PostgreSQL 17 database with `pg_trgm` and `vector`
   available. Apply the local administration steps in
   `deploy/postgres/init-roles.sh` and `deploy/postgres/workload-roles.sql` to set up
   the owner, the server/worker DML group, the gateway roles and the extensions.
   Configure the full-DN certificate map for this Cell. The migration Job receives
   the owner's login. Each runtime receives its own certificate and login.
   For external PostgreSQL, `aidash setup-roles --superuser-url <url>` provisions
   the roles, ownership, default privileges and extensions. Configure TLS and
   the certificate map on that database before starting workloads.
3. Run the native migration command once as `aidash_owner`. Inspect `showmigrations` and verify
   replay, schema constraints, and configured Federation and identity settings before
   accepting writes.
4. Start the new server and worker roles. Verify health, authentication, a scoped
   workflow, SSE reconnection, and the configured Node Registrations.

This cutover starts a new database; it does not transfer existing workspaces,
identities, credentials, or active Runs. Keep the old deployment/database intact
for rollback. Stop all new writers before restoring the old configuration.
Never let old and new migration engines manage the same application schema.

## Physical schema verification

`test-migration-schema.py` compares the shared migration bootstrap on a unique empty
`template0` database with a read-only PostgreSQL reference built from the immutable
native revision `cd29635a9937133d2e81cca44857bea331446cc5`. This reference includes
native memory, vector, and PGroonga additions. Prepare it with `aidash migrate`
using binaries, settings, and migration sources from that exact revision in an
isolated deployment directory; do not rebuild the reference from the working tree.
The frozen reference identities are checked into
`scripts/migration-schema-reference.json`; verification does not need the original
Git object, so shallow clones and squash merges retain the reference ledger.
The reference must match that manifest, and the target must have exactly the
`(app, name)` identities registered in its current sources, with no retired ledger.
New migration files are included automatically without a hard-coded record count.

```bash
python3 scripts/test-migration-schema.py \
  --aidash /absolute/path/to/aidash \
  --manage /absolute/path/to/manage \
  --postgres-container aidash-schema-reference \
  --postgres-port 54370 \
  --reference-database aidash_reference
```

The verifier repeats `manage migrate` and runs
`makemigrations --state-source files --dry-run --check`. It compares all public
tables, columns, constraints, indexes, triggers, functions, aggregates, sequences, and the
`pg_trgm` and `vector` extensions. Names, types, defaults,
generated columns, key definitions, deferred/validated flags, index predicates,
trigger enablement/function bodies, and sequence ownership/settings must match
verbatim. Counts alone never establish parity. The script removes only its own
target database and writes complete catalogs, ledgers, command exit codes, source
state, and executable hashes under `private/schema-parity/`. Intentional physical
schema changes require a separately reviewed immutable reference update.

The native memory additions end with generated state-only ORM metadata checkpoints
for execution, knowledge, and registry. These reconcile composite-key and field
metadata and exclude procedural checks and references from the ORM snapshot, while
retaining the physical constraints established by the preceding migrations.

Binding and native memory histories converge in `registry/0015_binding_memory_merge` and `execution/0011_binding_memory_merge`. The registry merge preserves strict Agent Bindings, Host lifecycle validation and native memory operations. Agent memory-role references derive from qualified Binding targets. These migrations depend on both histories and leave their existing migration identities unchanged.

`registry/0018_prompt_cache` admits the Agent `prompt_cache` key (`off` or `explicit`) in the Agent Binding contract and the model `cache_mode` key in the `registry_model_config` allowlist. It builds on the `registry/0017_projection_versions` Agent contract and edits the current model constraint read from the catalog (`pg_get_constraintdef`), so earlier additions such as `provider_credential` and `projection_versions` survive; the edit raises if its allowlist anchor is missing. The separate `registry_model_cache_mode` constraint limits `cache_mode` to `none`, `automatic` or `explicit`. The database does not enforce the explicit-caching slug allowlist; Registry validation does. Function bodies and catalog-driven constraint edits have no typed Reinhardt operation, so the migration uses reversible SQL assets. The reverse migration restores the 0017 Agent contract and removes only the `cache_mode` additions. Its precondition is that no registry Definition or Agent Package carries either key: pre-0018 binaries reject such configs and registered Definitions are immutable, so a read-only guard refuses the rollback with SQLSTATE `55000`. Restore the pre-upgrade database backup instead.

`registry/0019_deferred_exposure` admits the Agent `exposure` key (`legacy@1` or `deferred@1` with its byte budgets), Binding `exposure` (`eager` or `deferred`) under `deferred@1`, and the `core.exposure@1` and `skill_asset_read` builtin descriptors. It builds on the `registry/0018_prompt_cache` Agent contract, keeping its `projection_version` and `prompt_cache` keys, and adds `exposure` to the current installation guard's Agent override allowlist read from `pg_get_functiondef`; the edit raises if its anchor is missing. Rollback restores the `0018_prompt_cache` function bodies and withdraws the override. Function bodies and catalog-driven edits have no typed Reinhardt operation, so they live in SQL assets.

`registry/0020_model_streaming_config` admits the model `streaming` and `stream_stall_timeout_secs` keys. It edits the current `registry_model_config` allowlist read from `pg_get_constraintdef` and the model section of the current installation guard read from `pg_get_functiondef`, so earlier additions such as `cache_mode` and the `registry/0019_deferred_exposure` Agent `exposure` override survive; each edit raises if its anchor is missing. The separate `registry_model_streaming` constraint validates the types. Rollback refuses while any model Definition, Package or installation override uses the keys, then withdraws exactly those edits. Catalog-driven edits have no typed Reinhardt operation, so they live in SQL assets.

`registry/0021_tool_parallelism` (after `registry/0020_model_streaming_config`) replaces the Agent Binding and descriptor contract functions. They now accept the Agent `tool_parallelism` ceiling (1–16) and a descriptor, Tool Binding or Bundle Binding `narrow.concurrency` restriction (`sequential` or `shared_read`), and keep the `projection_version`, `prompt_cache` and `exposure` fields of `registry/0019_deferred_exposure`. It adds `tool_parallelism` to the current installation guard's Agent override allowlist read from `pg_get_functiondef`; the edit raises if its anchor is missing, and leaves the `0020_model_streaming_config` model section intact. Existing rows are unchanged; the reverse migration refuses to run while any Definition, Package or installation declares `tool_parallelism` or `narrow.concurrency`, or while an unfinished Run's Binding snapshot pins a shared-read core operation (`file_read`, `file_search`, `skill_list`, `skill_load`) or a concurrency restriction, because those provider contract digests encode `concurrency` and earlier binaries reject them. It then restores the `0019_deferred_exposure` Agent Binding and descriptor bodies and withdraws the override.

`registry/0022_context_policy` (after `registry/0021_tool_parallelism`) replaces the Agent Binding contract function so it accepts the Agent `context_policy` key with the constraints of `ContextPolicy::validate`: version `context-recovery/1`, `preserve_recent` 6–1000, `overflow_retries` 0–4, `overflow_shrink` 0.5–0.9, and an optional `summary` naming an exact model reference with `max_tokens` 256–4096 and `call_budget` 1–64; unknown keys are rejected. It keeps the 0021 body otherwise, including `tool_parallelism`, `exposure`, `prompt_cache` and `projection_version`. Context Policy is not an installation override, so the installation guard is unchanged. Existing rows are unchanged; the reverse migration refuses to run while any Definition, Package or installation declares `context_policy`, or while an unfinished Run's Binding snapshot pins an Agent definition declaring one, and otherwise restores the `0021_tool_parallelism` body. The function body has no typed Reinhardt operation, so it lives in SQL assets.

`execution/0012_inference_usage` creates the per-attempt Usage Record table with typed operations, including its Run reference, outcome and count checks, `created_at` default and `(run_id, outcome)` lookup index. The generated state-only checkpoint `execution/0013_inference_usage_model_state` removes those from the ORM snapshot without dropping them physically. `projection_version` is `integer` because the pinned ORM model macro has no Rust mapping for `smallint`.

`execution/0016_context_journal` follows `execution/0015_inference_progress_state`
and creates the append-only `run_context_events`
Context Journal and `context_compaction_attempts` with typed operations: composite
`(run_id, seq)` key, cascading Run references, origin/stage/outcome CHECKs, a
`(run_id, stage)` lookup index and a partial unique index allowing one unsettled
attempt per Run. Only the two `atomic_write_guard` statement triggers use
`RunSQL`, because the typed API cannot express trigger DDL. Like the desktop
schema, this physical migration is database-only and precedes its state-only
model snapshot `execution/0017_context_journal_model_state`. `runs.context`
remains the lossy projection; stored projections written before the journal are
upgraded when decoded, and their first save, or the worker before their first
pruning or summary, journals those events as `imported`.

`execution/0020_research_evidence` (after `execution/0019_summary_allowance_state`) creates the Run-scoped Research evidence tables `research_attempts`, `research_sources`, `research_snapshots` and `research_fragments` with typed operations. Snapshots and fragments reference their parent through `(run_id, id)` composite keys, so evidence can never point at another Run's snapshot; every table cascades with its Run. `research_attempts` is unique per `(run_id, invocation_key)`, records the Search account holder's account and price together or not at all, and has a partial `(account_id, created_at)` index for monthly limits. The generated state-only checkpoint `execution/0021_research_evidence_model_state` removes the checks, references, defaults and index from the ORM snapshot without dropping them physically.

`execution/0025_decision_evidence` (after `execution/0024_estimate_calibration_state`) creates the Decision Evidence tables `decision_attempts`, `decision_evidence`, `decision_states` and `decision_outcomes` with typed operations. Every table cascades with its Run and records the Decider by its exact pin as JSONB, never through a Registry reference. `decision_attempts` is keyed by the stable attempt identity and keeps the reserving worker and Run revision; its CHECKs tie `pending` to a missing `finished_at` and `answered` to stored answers. A partial unique index allows one `applied` or `shadow` snapshot per decision, so only rejected snapshots repeat. Retained state references its evidence through `(run_id, evidence_id)`, so it can never point at another Run's evidence. Only the four `atomic_write_guard` statement triggers use `RunSQL`, because the typed API cannot express trigger DDL. Like `execution/0016_context_journal`, this physical migration is database-only and precedes its generated state-only snapshot `execution/0026_decision_evidence_model_state`.

`execution/0027_url_intents` (after `execution/0026_decision_evidence_model_state`) creates `url_intents`: the pages a person asked one Run to read, recorded beside the input that carried them instead of in its text (ADR 0052). A row without `input_key` belongs to the Run's Task; any other names a run input's idempotency key. It cascades with its Run, bounds `pages` to one to five entries and has a `run_id` lookup index. The generated state-only checkpoint `execution/0028_url_intents_model_state` removes the check, reference, default and index from the ORM snapshot without dropping them physically.

`registry/0023_research_providers` (after `registry/0022_context_policy`) admits the research contract Node providers (`research.brave@1`, `research.page@1` and `research.fixture@1` with their fixed operations and tiers, no transport and no lifecycle) in `aidash_descriptor_is_valid`. The function body has no typed Reinhardt operation, so it is a reversible SQL asset. It extends the `0021_tool_parallelism` body, keeping its concurrency narrowing rules, and rollback restores that body. It does not delete research descriptors already registered, whose later rewrites the NOT VALID registry checks then reject, so remove research packages before rolling back.

`registry/0028_tool_transport_secrets` (after `registry/0027_remove_legacy_installations_state`) removes `credential_env` from the HTTP and MCP transports accepted by `aidash_tool_config_is_valid` (#296): a Tool never names a Deployment secret. The function body has no typed Reinhardt operation, so it is a reversible SQL asset, and rollback restores the `registry/0001` body. The registry checks are NOT VALID, so a Tool stored before this migration keeps its row; the server refuses its transport when the Tool runs.

`registry/0030_plan_connection_models` (after `registry/0029_completion_policy`; like it and `registry/0028_tool_transport_secrets`, it follows the Tenant Registry migrations of #243) admits Plan Connection models (#159): it adds `plan_connection` to the current `registry_model_config` allowlist and widens its provider to `openrouter` or `chatgpt`, both read from `pg_get_constraintdef` and raising if an anchor is missing. The separate `registry_plan_connection_config` check makes a `chatgpt` model name `plan_connection = "chatgpt"` and OpenAI's endpoint without a Provider Credential, and keeps every other model from naming a Plan Connection. Rollback refuses while any model Definition uses a Plan Connection, then withdraws exactly those edits. Catalog-driven edits have no typed Reinhardt operation, so they live in SQL assets. `identity/0022_plan_connections` (after `identity/0021_tenancy_state`) and `identity/0023_plan_connection_constraints` create the Plan Connection tables and their checks, keys and cascading Run pins with typed operations.

`registry/0031_model_request_estimator` (after `registry/0030_plan_connection_models`, and like it after the Tenant Registry migrations of #243) admits the model `request_estimator` key of #179 (ADR 0017), which the dashboard sends as `calibrated` for every new model version (#367). It adds the key to the current `registry_model_config` allowlist read from `pg_get_constraintdef`, raising if the anchor is missing. The separate `registry_model_request_estimator` check limits the value to `bytes` or `calibrated`. Rollback refuses with SQLSTATE `55000` while any model Definition carries the key, then withdraws exactly those edits. Catalog-driven edits have no typed Reinhardt operation, so they live in SQL assets.

`registry/0032_degraded_context` (after `registry/0031_model_request_estimator`) admits the `workspace_retrieval` source key `on_unavailable: pause | degrade` of #234 (ADR 0059) by replacing `aidash_context_is_valid`; no other adapter may carry it. Rollback refuses with SQLSTATE `55000` while any source Definition or Marketplace package declares the key (the package count is skipped when `packages` lives in another database), then restores the `registry/0011_binding_contract` validator. A PostgreSQL function body has no typed Reinhardt operation, so it lives in SQL assets.

`registry/0034_research_view` (after `registry/0033_row_level_security`, and like `registry/0031_model_request_estimator` after the Tenant Registry migrations of #243) admits the research `view` operation for `research.page@1` and `research.fixture@1` in `aidash_descriptor_is_valid` (#312). The function body has no typed Reinhardt operation, so it is a reversible SQL asset; it extends the `0023_research_providers` body and rollback restores that body. It does not delete descriptors that already declare `view`, whose later rewrites the NOT VALID registry checks then reject.

Before this native history is released, the same current function also admits the exact `core.preview@1` Sandboxed descriptors for `live_preview_start` and `live_preview_stop` (#405). Neither operation has a transport or lifecycle; all other providers, tiers, and descriptor fields remain subject to the existing checks.

`registry/0035_decider_kind` (after `registry/0034_research_view`, and like `registry/0031_model_request_estimator` after the Tenant Registry migrations of #243) removes the `compactor` kind (#108 Part B, ADR 0042): it drops `registry_compactor_config` and replaces `registry_kind_check` with a list that names `decider` instead. A Decider's configuration is validated by the application. Aidash is undeployed, so there is no data rewrite: the new check fails while a compactor entry exists, and such entries must be registered again as Deciders. Typed constraint operations suffice. The generated state-only checkpoint `registry/0036_decider_kind_state` swaps `compactor` for `decider` in `registry_kind_model_enum_check`.

`registry/0038_agent_plugin_copies` (after `registry/0037_tenant_owned_row_level_security`) creates `agent_plugin_copies` with typed operations (#414, ADR 0072): the Tenant's copy of each imported Agent Plugin, keyed by `(tenant, digest)` where `digest` is the plugin's tree digest. A row keeps the serialized loaded plugin (`plugin`), every fetched file (`files`, text or base64) and the paths the Agent Plugins specification forbids (`denied`). Checks require the `sha256:` digest form, the digest in `plugin` to equal the key and the three documents to have their JSON types. The copy exists before the Agent version that pins it, so the table has no key into `registry`; it references the Tenant root record through `agent_plugin_copies_tenant_root_fkey`. Rows are immutable: the repository inserts with `ON CONFLICT DO NOTHING` and never updates. `registry/0039_agent_plugin_copies_state` is the generated state-only checkpoint.

`registry/0040_agent_plugin_copies_row_level_security` (after `registry/0039_agent_plugin_copies_state` and `identity/0028_tenancy_policy_functions`) enforces the forced Tenant policy on `agent_plugin_copies`, as `registry/0037` does for the tables that gained a `tenant` column in #265. It is a database-only `RunSQL` migration whose assets are the policy template rendered for the one table.

`registry/0041_agent_plugins_definition` (after `registry/0040_agent_plugin_copies_row_level_security`) replaces the Agent Binding contract function so it accepts the Agent `agent_plugins` key of #414: an array of at most 8 objects, each with a `sha256:` `digest`, string `name` and `source`, `skills` and `findings` arrays and a `servers` object. An explicit null is rejected, and a plugin that carries Skills lets the Agent's instructions be empty, as a Skill Binding does. `AgentBindings::validate` checks the rest. It keeps the `0029_completion_policy` body otherwise. Rollback refuses with SQLSTATE `55000` while any Agent definition declares `agent_plugins` or any Run pins an Agent definition that does, then restores the `0029_completion_policy` body. The function body has no typed Reinhardt operation, so it lives in SQL assets.

`registry/0045_agent_plugin_settings` (after `registry/0044_foreign_key_relations_state`) replaces the Agent Binding contract function so it accepts the Agent `agent_plugin_settings` key of #414: what an Agent version decides about the servers of the plugins it takes in (ADR 0072). The key is an object whose members are objects, plugin name to server name to settings. A settings object holds only `tools` (an array of strings, or null), `exposure` (`eager` or `deferred`, or null) and `read_only` (an array of objects with a string `name` and a string `schema_digest`). An explicit null is rejected for the key and for `read_only`, whose Rust fields have no `Option`. `AgentBindings::validate` checks the rest: that each key names an attached plugin and server, the name and count limits, and the digest format. It keeps the `0042_external_services` body otherwise, including External service Bindings. Rollback refuses with SQLSTATE `55000` while any Agent definition declares `agent_plugin_settings` or any Run pins an Agent definition that does, then restores the `0042_external_services` body. The function body has no typed Reinhardt operation, so it lives in SQL assets.

`workspaces/0008_publishing_run` (after `workspaces/0007_model_state`) adds a nullable `run_id` to `messages` and `artifacts` with typed `AddColumn` operations. It records the Run that published the text on this Node, so a Source citation in it resolves only against that Run's Research evidence. It has no foreign key: the value outlives a deleted Run, so such a citation reads as unavailable rather than as text nobody published. Existing rows keep `NULL`, and rollback drops both columns.

`execution/0029_research_retention` (after `execution/0028_url_intents_model_state`) adds `purged_at` and `purge_reason` to `research_snapshots` with typed operations. A check keeps both set or both null, limits the reason to `retention` or `revocation`, and requires a Purged snapshot to keep no contents (`lines = '[]'`, `text_bytes = 0`). A partial index on unpurged snapshot ids serves the retention sweep. It also creates `research_revocations`, keyed by Run with no reference to `runs`, so the audit record of an Evidence Revocation outlives its Run (ADR 0046), with a `(tenant, revoked_at)` index for listing. The generated state-only checkpoint `execution/0030_research_retention_state` records the columns and table in the ORM snapshot without the checks and indexes.

`execution/0031_research_originals` (after `execution/0030_research_retention_state`) records, for a snapshot of a paginated source, its page count, the pages that carry no text, and the digest and size of its original, with typed `AddColumn` operations (#312, ADR 0053). A check keeps the digest and size set together, bounds the size to 16 MiB and allows `original_retained` only while the snapshot is not purged. It creates `research_originals`, keyed by snapshot with a cascading reference to `(run_id, id)` of `research_snapshots`, so that reading a snapshot never loads its original; a purge or an Evidence Revocation deletes the rows, and a `run_id` index serves the per-Run limit. The generated state-only checkpoint `execution/0032_research_originals_state` records the columns and table without the checks and index.

`execution/0033_research_event_run_index` (after `execution/0032_research_originals_state`) adds the partial expression index `events_tool_run` on `(data ->> 'run_id')` for `tool.started` and `tool.completed` events, which Evidence Revocation and the retention sweep redact per Run. It changes no model state, so it has no state-only checkpoint.

`execution/0034_tokenized_estimate_confidence` (after `execution/0033_research_event_run_index`) replaces the `inference_usage_estimate_confidence` check with typed constraint operations, so that a Usage Record may carry the `tokenized` confidence of a Token Encoding (#276, ADR 0017) and no longer the unused `exact`. The check has been enforced apart from the ORM state since `execution/0013_inference_usage_model_state`, so the migration is database-only and has no state-only checkpoint.

`execution/0035_run_semantic_retry_cycle` (after `execution/0034_tokenized_estimate_confidence`) adds `runs.semantic_retry_cycle`, an integer that defaults to 0, with a typed `AddColumn` (#291, ADR 0057). It holds the Run's Retry Cycle: an authorized manual retry of a semantic pause increments it, and it never decreases. `knowledge/0032_memory_attempt_retry_cycle` (after `knowledge/0031_embedding_provider_keys`) adds `memory_model_attempts.cycle`, which also defaults to 0, so a native-memory retry ledger counts only the attempts of the current cycle. Existing Runs and attempts belong to cycle 0. Both columns are in the model state, so neither migration needs a state-only checkpoint, and rollback drops both columns.

`execution/0037_research_page_images` (after `execution/0036_row_level_security`) adds the page image of an Evidence fragment (`image_page`, `image_media_type`, `image_width`, `image_height`, `image_digest`) to `research_fragments` with typed operations (#312, ADR 0053). It replaces the `research_fragments_lines` check so that a fragment is either a passage (no image columns, `line_start >= 1`) or one PNG page image of at most 1568 pixels per edge with no lines. It creates `research_page_images`, keyed by fragment with a cascading reference to `research_fragments`, at most 1 MiB per image, so that reading fragments never loads image bytes; an Evidence Revocation deletes the rows, and a `run_id` index serves the per-Run view limit. The generated state-only checkpoint `execution/0038_research_page_images_state` records the columns and table without the checks and index.

`execution/0041_decision_evidence_v3` (after `execution/0040_research_account_terms_state`) moves Decision Evidence to version 3 (#108 Part B, ADR 0056) with typed operations. `decision_attempts` gains `question_digest`, the commitment to the definitions of the questions an attempt asked, and its shape check requires the digest form. `decision_evidence` admits the `staged` outcome and the `incomplete_answers` reason, and the partial unique index `decision_evidence_final` now keeps one `applied`, `staged` or `shadow` snapshot per decision. Aidash is undeployed, so version 2 rows are not migrated: the new column has no default, and the migration fails while a Decision Attempt exists. The generated state-only checkpoint `execution/0042_decision_evidence_v3_state` records the column in the ORM snapshot without the checks.

`execution/0044_decision_routes` (after `execution/0043_tenant_owned_row_level_security`) moves Decision Evidence to version 4 for Decider Routes (#153, ADR 0066) with typed operations. `decision_attempts` gains `retry`, the step's outage retry, and `route`, the Decider Route the attempt asked; a decision identity commits to both, so each Route and each retry is a decision of its own. The shape check requires both to be non-negative. Aidash is undeployed, so version 3 rows are not migrated: the new columns have no default, and the migration fails while a Decision Attempt exists. The generated state-only checkpoint `execution/0045_decision_routes_state` records the columns in the ORM snapshot without the checks.

`identity/0020_tenancy_schema` (after `identity/0019_provider_authorizations`) creates the Tenant root records (`tenants`, ADR 0050), `personal_tenants` and `tenant_invitations` (indexed by Tenant with `expires_at` and with `created_at`) with typed operations, adds the addressing `tenant` and `invitation_id` columns to `dashboard_registration_requests` (indexed with `status` and `expires_at` for one Tenant's pending requests) and `invitation_id` to `dashboard_administration_history`, and references `authorization_bundles.tenant` to its root record. A reversible SQL asset backfills a root record for every existing policy bundle, and a Personal Tenant link for every `personal-<identity>` Tenant, before the reference is added. Making `dashboard_administration_history.identity_id` nullable is the one `ALTER TABLE` statement in `RunSQL`: the pinned typed `AlterColumn` renders no `NOT NULL` change for PostgreSQL ([#6803](https://github.com/kent8192/reinhardt-web/issues/6803)). The state-only checkpoint `identity/0021_tenancy_state` records the matching models.

`identity/0024_tenant_retention_rules` (after `identity/0023_plan_connection_constraints`) creates `tenant_retention_rules`, one row per Tenant that keeps its own snapshot periods, and `tenant_retention_rule_history`, one row per change, where a cleared change has no periods (ADR 0045). Checks bound every period to ten years. The tables carry a `tenant` column; their row-level policies come with RLS step 3 (#264). The generated state-only checkpoint `identity/0025_tenant_retention_rules_state` records both tables in the ORM snapshot without the checks and index.

`identity/0026_plan_connection_identity` (after `identity/0025_tenant_retention_rules_state`) adds `plan_connections.identity_id`, the External Identity that connected a Plan Connection (#315), and `run_plan_connections.identity_id`, the identity a Run's pin was admitted for. A connection serves calls only while that identity is the only active one mapped to its subject, and is retired once that identity's Mapping is disabled; a pin serves only while the connection still names its identity, so a reconnection by another identity ends the Runs admitted before it. Both columns are `NOT NULL` without a default or backfill: no Deployment holds Plan Connections yet, so a database that already has one must disconnect it, which deletes its pins, before migrating. The database-only `identity/0027_plan_connection_identity_reference` references both to `dashboard_identities`, like every other `identity_id` column, with no cascade: identities are never deleted.

`identity/0028_tenancy_policy_functions` (after `identity/0027_plan_connection_identity_reference`) creates the row-level policy functions `aidash_deployment_scope()` and `aidash_scope_tenant()` (#264). `execution/0036_row_level_security` (after `execution/0035_run_semantic_retry_cycle`), `federation/0010_row_level_security` (after `federation/0009_pinned_delegations_state`), `identity/0029_row_level_security`, `knowledge/0033_row_level_security` (after `knowledge/0032_memory_attempt_retry_cycle`), `marketplace/0010_row_level_security` (after `marketplace/0009_remove_compatibility_gate_state`) and `registry/0033_row_level_security` (after `registry/0032_degraded_context`) each also depend on it and enforce the forced policy on their app's Tenant-owned tables; see Row-level policies above. All seven are database-only `RunSQL` migrations with reversible SQL assets.

`identity/0030_tenant_deletions` (after `identity/0029_row_level_security`) creates `tenant_deletions`, one Deployment-wide row per recorded Tenant Deletion (ADR 0060), referencing the Tenant's root record and the acting External Identities. A check ties each actor kind to its identity and forbids a purged deletion from being restored. A partial unique index keeps at most one unrestored deletion per Tenant, which every authenticated boundary checks, and a second partial index orders the deletions awaiting purge by their deadline. The generated state-only checkpoint `identity/0031_tenant_deletions_state` records the model without the checks and indexes. The same migration holds the purge state (ADR 0061): `purge_step` (the step that runs next or keeps failing), `purge_failures` and `purge_error` with `purge_failed_at` (what the failed step reported), `purge_lease` and `purge_leased_until` (the worker that owns the purge, and until when; every destructive step locks the row and checks it still holds the lease, and a restore is refused while one does) and `audit_erased_at` (when the audit history that outlived the purge was deleted). The checks keep the step a known one, the error set whenever failures are counted, and a purged deletion free of progress, and a third partial index serves the sweep that deletes audit history. `identity/0004_references` creates neither `authorization_revisions_tenant_fkey` nor the foreign key from `authorization_catalog_history` to `authorization_catalog`: audit history is kept after purge and must not reference data purge deletes, so both reference only their Tenant's root record.

`identity_approval_preferences`, `identity_approval_rules` and `identity_thread_approval_modes` hold a person's own Approval Mode and Approval Rules (#411, ADR 0076). Aidash is undeployed, so they are edited into the baseline, as the Tenant column was: tables in `identity/0002_tables`, keys and the unique rule index in `identity/0003_keys_indexes`, the `<table>_tenant_root_fkey` references in `identity/0004_references`, the ORM snapshot in `identity/0007_model_state`, and the row-level policies in the `identity/0029_row_level_security` assets. `identity_approval_preferences` is keyed by `(tenant, subject)` and keeps the default mode, the Answer Deadline (#413) and when the person accepted the risk of Bypass; a check refuses `bypass` as the default before that. `identity_approval_rules` is keyed by `(tenant, id)`; its unique index on `(tenant, subject, kind, effect, target)` also serves the per-approval read of one owner's rules and refuses a rule stored twice. `identity_thread_approval_modes` is keyed by `(tenant, thread_id, subject)` and has no reference to the workspaces app: the endpoint checks that the Thread exists. A development database made before this change is recreated.

`identity_tenant_approval_settings` holds the approval Decider a Tenant chose for the Auto Approval Mode (#412, ADR 0077), keyed by `(tenant)`. A Tenant without a row uses the built-in `aidash.approval-decider`; a row whose `decider_id` and `decider_version` are both null (a check ties them together) is a Tenant that reset to it, and its `revision` keeps counting. It is edited into the baseline for the reason the approval tables above were: `identity/0002_tables`, `identity/0003_keys_indexes`, `identity/0004_references` (`identity_tenant_approval_settings_tenant_root_fkey`), the ORM snapshot in `identity/0007_model_state` and the row-level policy in the `identity/0029_row_level_security` assets. The same change widens two checks of `execution/0041_decision_evidence_v3`: `decision_evidence_outcome` also accepts the approval outcomes `allowed` and `blocked` and the reasons `clear`, `data_exfiltration`, `destructive`, `beyond_request`, `injected`, `boundary` and `unavailable`, and `decision_evidence_final` also makes an `allowed` or `blocked` decision final. An approval decision is keyed by its evidence identity, which commits to the approval, the Decider, the Route and the state, so a retry under another worker finds the evidence it already recorded. A development database made before this change is recreated.

`identity/0033_demo_data` (after `identity/0032_tenant_owned_row_level_security`) creates the three tables of Demo data (ADR 0079, ADR 0080) with typed operations. `demo_data_loads` is Deployment-wide: one row per pair of `demo-data` inputs that loaded to completion, keyed by the lowercase hex SHA-256 of their canonical JSON, written last in its own transaction so a rerun with the same digest changes nothing. `demo_tenants` is Deployment-wide and names a Tenant (purge deletes it with the Tenant): it maps a structure key (`[a-z][a-z0-9-]{0,31}`) to the Tenant name assigned to it, one key per Tenant, because Tenant labels are not unique. `demo_reservations` is Tenant-owned: it reserves a fictional subject of the Tenant for a lowercase email address, unique per `(tenant, email)`, and a check keeps `spent_at` and `spent_by` (an External Identity) set together. It references the Tenant root record through `demo_reservations_tenant_root_fkey`. `identity/0034_demo_data_state` is the generated state-only checkpoint, and `identity/0035_demo_reservations_row_level_security` (after it and `identity/0028_tenancy_policy_functions`) enforces the forced Tenant policy on `demo_reservations` with a rendered `RunSQL` asset, as `registry/0040` does.

`execution/0049_foreign_key_relations_state`, `federation/0012_foreign_key_relations_state`, `identity/0039_foreign_key_relations_state`, `knowledge/0035_foreign_key_relations_state`, `registry/0044_foreign_key_relations_state` and `workspaces/0010_foreign_key_relations_state` (each after its app's previous leaf) are state-only. They record in the ORM snapshot the foreign keys that model fields now declare with `#[rel(foreign_key, shared_fields = ["tenant"], db_constraint = ...)]`, with the names, columns and actions that the `*_references` migrations and later migrations already created in PostgreSQL. A foreign key whose column is part of the primary key, or that is a generated column, stays a plain `_id` field and out of the snapshot. `registry/0044` is listed in `TENANT_REGISTRY_MIGRATIONS`.

`execution/0050_mcp_elicitation_kind` (after `0049_foreign_key_relations_state`)
adds `MCP_ELICITATION` to the physical human-request kind check with typed
Reinhardt constraint operations. `0051_mcp_elicitation_state` updates the ORM enum
state. Rollback's restored check refuses existing MCP elicitation rows rather
than deleting them. Deploy API servers and workers together before enabling
these requests; older binaries cannot decode the new kind.
`registry/0045_context_sources` (after `0044_foreign_key_relations_state`) validates the optional native `context_source` declaration and the required workspace-observation source (#110, ADR 0086). Exact Tool and Decider references remain admission and live-authority checks. The migration replaces PostgreSQL JSON validation functions using DDL because Reinhardt has no typed function-body operation. It changes no rows and rollback refuses while declarations requiring the new schema remain.

## Projection comparison evidence (#181)

`registry/0045_projection_measurement_config` (after
`registry/0044_foreign_key_relations_state`) adds the optional model
`provider_route` and `estimate_diagnostics` keys. It edits the current
`registry_model_config` allowlist from `pg_get_constraintdef`, retaining earlier
fields and refusing a missing anchor. An exact route records `tag`, `source`,
`verified_at` and `expires_at`; it is valid only for an OpenRouter model without
a Plan Connection. Diagnostics accept a supported Token Encoding and bounded,
per-projection calibration snapshots. These are observational inputs and do not
change an Agent's Projection Version or the runtime estimator. Separate
PostgreSQL validation functions and a named CHECK enforce their JSON shapes.
Catalog-driven constraint edits and PL/pgSQL function bodies have no typed
Reinhardt operation, so this database-only migration uses reversible DDL assets.
Definitions are immutable: rollback refuses with SQLSTATE `55000` while any model
definition contains either key, including an explicit null. Retain the migration
or restore the pre-upgrade database rather than rewriting registered versions.

`execution/0050_usage_evidence` (after
`execution/0049_foreign_key_relations_state`) extends `inference_usage` with
`purpose`, `requested_route`, `provider_identity` and `shadow_estimates` through
typed Reinhardt column operations. Historical records receive `purpose = 'main'`;
the migration then removes that default so a new dispatch supplies its purpose.
Main and Summary provider calls have distinct durable attempt records. Requested
routes are separate from bounded provider-reported identities; omitted provider
facts remain unknown. Shadow snapshots do not alter dispatch. The ordinary
column operations also update migration model state, so no separate state-only
checkpoint is needed. Rollback drops these evidence columns and loses their
contents; preserve required experiment exports first.

`execution/0051_compaction_provider_dispatch` (after
`execution/0050_usage_evidence`) adds nullable `provider_dispatched` to
`context_compaction_attempts` with a typed Reinhardt column operation. A Summary
journal entry is created before authorization and reservation, so its existence
alone does not prove provider I/O. New Summary attempts start false; the flag
becomes true in the same transaction as their durable Inference Usage dispatch.
Historical null remains unknown. Export consumers can exclude a proven
undispatched attempt from provider accounting, but must not treat null as zero
cost. The operation updates model state and requires no state-only checkpoint.
Rollback drops this evidence column and loses the distinction.

`knowledge/0036_memory_attempt_evidence` (after
`knowledge/0035_foreign_key_relations_state`) adds nullable `source_run_ids`,
`reserved_tokens`, `reserved_cost_micros` and `provider_usage` to
`memory_model_attempts` with typed Reinhardt column operations. These preserve
physical-call lineage, original reservations and actual provider observations
apart from settled policy tariffs. Historical rows remain null: the migration
does not invent old ownership or provider measurements. It also needs no
state-only checkpoint; rollback drops the added evidence columns and their
contents. Existing Tenant row policies continue to cover both attempt tables.

The [projection comparison guide](../../docs/projection-comparison.md)
describes the prompt-free diagnostic export, complete attempt inventories and
remaining live acceptance requirements. These migrations do not switch the
projection default or rewrite pinned definitions and Runs.

## Merged MCP and projection histories

`execution/0052_merge_mcp_and_usage_evidence` depends on both
`0051_mcp_elicitation_state` and `0051_compaction_provider_dispatch`.
`registry/0046_merge_agent_plugin_and_projection` depends on both
`0045_agent_plugin_settings` and `0045_projection_measurement_config`.
These empty merge migrations give each app one leaf while preserving the
original migration identities, dependencies, schema changes and rollback
guards. New migrations depend on the merged leaf. They perform no schema
operations and change neither retained MCP state nor projection behavior.

`registry/0048_plugin_marketplace_merge` joins the Registry merge above with
`0047_marketplace_recall_constraints`. This empty state-only migration keeps a
single Registry leaf without rewriting either history or changing stored data.
`execution/0058_research_projection_merge` and
`registry/0046_context_projection_merge` join the independent Research/approval
and projection evidence histories, and the Context Source and projection
configuration histories, respectively. Each empty state-only migration depends
on both existing leaves and changes no schema or data. Existing migration names,
dependencies and rollback guards remain intact; each app has one head for future
generation.

`registry/0048_context_marketplace_merge` joins that Registry history with
`0047_marketplace_recall_constraints`. This empty state-only migration keeps a
single Registry leaf without rewriting either history or changing stored data.

`execution/0059_research_history_merge` also joins
`0051_research_journal_results_state` to that Execution history. This empty
state-only migration preserves the durable Research result history and leaves
a single Execution head without changing either existing branch.

`execution/0106_node_research_merge` joins Node cancellation and Research/approval
histories with an empty state-only migration. Both existing histories and their
rollback guards retain their identities; no schema or stored data changes.

`execution/0060_plugin_research_merge` and `registry/0049_plugin_context_merge`
join the MCP and Research/approval histories, and the Agent Plugin and Context
Source histories, respectively. Both are empty state-only migrations. They
preserve the existing migration identities and give each app one leaf without
changing schema, retained inputs, or data.

`execution/0107_node_plugin_merge` joins the Node cancellation and MCP
continuation heads after their Research history merges. The empty state-only
migration preserves both histories and leaves one Execution head.
`execution/0084_invocation_tenant_secrets` (after `execution/0083_harness_contract_state`)
adds the nullable `tenant_secret_id`, `tenant_secret_version` and
`tenant_secret_host` of `invocations` with typed column operations (#310, ADR
0095). A tool call without a Tenant Secret leaves them null; a call that carried
one records which Tenant Secret, at which pinned version, went to which host,
never its value.

`execution/0085_egress_secret_records` (after `execution/0084_invocation_tenant_secrets`)
adds the nullable `secret_id`, `secret_version` and `secret_host` of
`egress_requests` with typed column operations (#310, ADR 0095). A request for
an External service without a Tenant Secret leaves them null; a brokered request
records the Tenant Secret, the pinned version its token names and the
destination host, never the value or a header value. The typed operations update
the ORM snapshot, so no state-only checkpoint is needed.

`execution/0119_egress_request_times` (after `execution/0118_blob_uploads`) adds
the nullable `admission_ms` and `settle_ms` of `egress_requests` with typed column
operations (#752). A record holds them once its outcome settles, so a record that
never settled and a record older than this migration leave them null. The typed
operations update the ORM snapshot, so no state-only checkpoint is needed.

`execution/0129_host_connection_limits` (after
`execution/0128_remove_generated_summary_state`) adds the nullable `error` and
`wait_ms` of `egress_scope_connections` and drops `suspended`,
`window_started_at` and `connections_in_window` from `egress_scope_state`, with
typed operations (#845). Nothing suspends a scope any more, so a suspended scope
opens again. A Host connection that held its limits records the code its client
received and its wait. Rows older than the migration leave the new columns
null. The reverse restores the state columns with their defaults, so every scope
comes back unsuspended. `execution/0130_scope_refusals` is database-only and
creates `egress_scope_refusals`, the per-minute counts of connections that ended
before they held a limit, with its index and the Tenant isolation policy that
`0110` gives the other scope tables; Reinhardt migrations cannot express row
policies. `execution/0131_scope_refusals_state` is its state-only checkpoint, as
`0111` is for `0109`.

## Home ledger recovery eligibility (#434)

`knowledge/0036_memory_recovery_eligibility` (after
`knowledge/0035_foreign_key_relations_state`) adds the required
`recovery_eligible_at` timestamp to `memory_bank_settings`. Existing rows receive
the migration timestamp, then the default is removed so application writers
explicitly record eligibility. Typed Reinhardt column operations preserve the
matching model state.

`knowledge/0037_recovery_evidence_merge` joins this history with
`knowledge/0036_memory_attempt_evidence` without changing either migration. It
is an empty state-only migration: both independent column changes apply before
the single Knowledge head, and no schema or model state is overwritten.

`execution/0097_provider_tool_usage` stores provider-reported tool counts. `registry/0061_provider_tools` extends the current descriptor and Agent binding validation with Provider tool contracts, preserving the prior functions by delegation.

`identity/0051_tenant_data_protection` adds each Tenant's current Data Protection Level and append-only setting history (#542). A missing row means Standard with model-call ZDR and the Plan Connection exemption enabled. Checks reject unknown levels and a Zero Data Retention policy with model-call ZDR disabled. `identity/0052_data_protection_row_level_security` applies the same forced Tenant-isolation policy as the other Tenant-owned tables; literal SQL is required because Reinhardt does not expose RLS policy operations.

`identity/0053_tenant_data_protection_state` records those two tables in ORM migration state. It executes no DDL; references, validity checks and row-level policies remain in the preceding database-only migrations.

`registry/0062_provider_warning_tools` extends the closed Provider tool validation functions with the warning-tier tools (advisor, subagent, model search, tool search, shell) without replacing the previous contracts; its reverse refuses to run while any such definition or pinned Run exists. `identity/0054_provider_warning_acknowledgment` adds the nullable exact disclosure text to `authorization_catalog_history`, filled only when a warning tool is approved. `execution/0098_provider_container` adds the nullable `runs.provider_container` pin (OpenRouter container id and network policy). OpenRouter has no container delete API, so the pin is kept after the Run ends.

`registry/0063_reference_set_limit` raises the most Reference files one Source can bind from 8 to 256 in the PostgreSQL context validator. The function body uses SQL assets because Reinhardt has no typed operation for replacing PostgreSQL functions. Reversal refuses while a Source or a Run snapshot holds more than 8.

`registry/0064_journal_tools` admits the built-in Journal descriptors while preserving the existing descriptor validation. PostgreSQL function DDL requires SQL assets. Reversal refuses while Journal definitions remain.
`registry/0067_optional_memory_roles` permits an Agent model role and an absent embedding in native memory definitions. Its PostgreSQL validation and reference trigger use SQL assets because Reinhardt cannot express function bodies. Reversal refuses while definitions use the new forms.
`registry/0076_delete_subnode_tool` admits the `delete_subnode` builtin, the renamed `subnode_dissolve` (#1012), judged exactly as the operation it replaces; `subnode_dissolve` stays declared for pinned Agents. `registry/0077_tool_parallelism_64` lets an Agent declare a Tool Parallelism of up to 64 (#1009), judging 17 to 64 as 16 with the previous validator. Both keep the previous body under a backup name, and their rollbacks refuse with SQLSTATE `55000` while stored definitions use what they admit.

`registry/0075_harness_contract_structured4` lets the Agent Bindings validator accept
`structured@4` (#1010), judging it exactly as `structured@3`; registration checks its Native pairing. It
copies the current body to `aidash_agent_before_structured4_0075`. Its rollback
refuses with SQLSTATE `55000` while definitions, packages or Run Binding
snapshots declare `structured@4`, then restores the `registry/0074_remove_research_providers` body.

`registry/0069_schedule_tools` admits the four `core.schedules@1` builtins (`schedule_create`, `schedule_list`, `schedule_update`, `schedule_delete`, #557) in `aidash_descriptor_is_valid`, and lets an Agent's `remove_default` name them in `aidash_agent_bindings_is_valid`, since they are default tools. It copies both current bodies to `aidash_descriptor_is_valid_before_schedules_0069` and `aidash_agent_before_schedules_0069`; a Schedule descriptor is checked with the established builtin rules of `core.tasks@1`, and every other `remove_default` entry by the previous rules, so nothing else is relaxed. PostgreSQL function bodies have no typed Reinhardt operation, so it is a reversible SQL asset. Reversal refuses with SQLSTATE `55000` while a registry tool declares `core.schedules@1` or an Agent removes a Schedule tool, then restores both previous bodies. It follows the Tenant Registry migrations of #243 and is listed in `TENANT_REGISTRY_MIGRATIONS`.

`registry/0073_agent_plugin_server_secrets` (after `registry/0072_remove_agent_external_service_draft_bindings`) lets an Agent definition name a pasted secret per remote server of an Agent Plugin in `agent_plugin_settings` (#954, ADR 0073 amended 2026-11-16). It wraps the Agent validator like 0061 and 0065: it checks and removes each server `secret`, then calls the earlier body. The function body is a SQL asset because Reinhardt cannot express PostgreSQL function bodies. Reversal refuses while definitions or Run snapshots name a server secret.

## Run control provenance and Safety Stops (#485, ADR 0101)

`execution/0075_run_control_provenance` (after `execution/0074_federated_preview_authority`)
adds `runs.control_revision` (bigint, default 0) and `runs.control_source` (text) with
typed column operations; existing Runs start at revision 0 with the Tenant as the
source. The model declares no default for the source, so the logical state drops it
the way `execution/0050_usage_evidence` does. The revision changes only when `control`
changes, so a Safety Stop's expected revision is not made stale by worker progress.

`execution/0076_run_control_trigger` is database-only. It restores the physical
`'tenant'` default of `control_source` for writers that name no source, and adds the
CHECK that the revision is not negative. Reinhardt has no trigger
operation, so the function `aidash_run_control_provenance` and its `BEFORE UPDATE OF
control` trigger on `runs` are the documented raw-SQL exception. A writer that updates
`control_revision` itself (the ordinary control path and a Safety Stop) is left alone;
every other writer that changes `control` gets the revision bumped and is attributed to
`system`. Its reverse drops the trigger and function.

`execution/0077_run_safety_stops` creates the audit record and replay receipt, one row
per accepted or no-op command, with typed operations. `run_id` has no foreign key,
because the record is audit history that outlives the Run, its Workspace and the purge
of its Tenant (it is classified `audit`, erased by `audit_retention_days`). Its Tenant
reference is the usual root record. `(tenant, caller_key, operation_id)` is unique, and
CHECKs bound the reason to 1 to 1000 characters and tie `identity_id` to a browser actor.
`execution/0078_run_safety_stops_row_level_security` adds the tenant policy template
through `RunSQL`, and `execution/0079_run_safety_stops_state` is the generated state-only
snapshot that leaves the physical constraints and indexes to `0077`.

`workspaces/0015_attachment_objects` adds an immutable object reference and
optional decoded-media measurements to Thread Attachments. Existing inline bytes
remain readable until startup backfill verifies and moves them; new attachments
use `core_objects`. PostgreSQL nullability is changed with `RunSQL` because the
pinned typed `AlterColumn` cannot express it (#6803). Reversal refuses while any
attachment has no inline content. `0016_attachment_content_state` records the new fields and nullable bytea in
ORM state. The object reference is Tenant-scoped and cascades
on object deletion, allowing a deleted Tenant's object purge to run before row
purge. The object store's intents recover uncommitted files after a crash.

`workspaces/0017_attachment_wav_rendition` adds a nullable, tenant-scoped immutable WAV rendition reference and its integrity metadata. The three fields are set together when a route first needs the rendition; deleting the attachment makes both objects reclaimable. `0018_attachment_wav_rendition_state` records the fields in model state.
`execution/0086_invocation_connections` (after `execution/0085_egress_secret_records`)
adds nullable `invocations.connection_id` with a typed Reinhardt operation (#554,
ADR 0100). It records the person's OAuth Connection used by dispatch, never a token.

## Harness Contract versions (#531)

`registry/0050_harness_contract` (after `registry/0048_context_marketplace_merge`
and `registry/0045_agent_plugin_settings`)
replaces `public.aidash_agent_bindings_is_valid` so the optional
`harness_contract` key accepts `legacy@1`, `structured@1` or `structured@2`;
omitted and explicit null are accepted so definitions written before #531 keep
their bytes. `AgentBindings::validate` rejects a structured version whose
Projection Version is not Native. PostgreSQL function bodies have no typed
Reinhardt operation, so the replacement and its 0045 restore live in reversible
SQL assets. Rollback refuses while definitions, packages, or Run Binding snapshots declare the key; restore the pre-upgrade backup to recover. It is database-only and changes no model state.

`execution/0082_harness_contract` (after `execution/0081_lease_recoveries`)
adds `inference_usage.harness_contract` with typed column operations. Historical
Usage Records receive `1` (`legacy@1`); the migration then removes the default so
every new dispatch supplies the pinned version, and a check keeps it positive.
The generated state-only checkpoint `execution/0083_harness_contract_state`
drops that check from the ORM snapshot again, because it is enforced apart from
model state like the earlier `inference_usage` checks. Rollback drops the
evidence column and loses the recorded versions.

`registry/0055_remove_structured_harness_contracts` (after
`registry/0054_remove_agent_cluster`) stops the Agent Bindings validator from
accepting the removed `structured@1` and `structured@2` (#532). Stored pins are
not rewritten, because a Run Binding snapshot keeps a serde digest of each pinned
definition that SQL cannot recompute; before any DDL, the migration refuses
while Agent definitions, Marketplace packages or Run Binding snapshots still
declare either version. Rollback restores the 0054 body.

`registry/0052_harness_contract_structured3` lets the Agent Bindings validator accept
`structured@3` (#532). Its rollback restores the 0050 body and refuses while
definitions, packages or Run Binding snapshots declare `structured@3`.

`registry/0051_harness_plugin_merge` joins the Harness Contract and Agent
Plugin/Context Source heads. The Harness Contract validator extends the Agent
Plugin settings validator, including its compaction rules, and restores that
validator on rollback. The join is an empty state-only migration that preserves
existing identities and one leaf per app.

## Remote reads record whether the Node is the reader's own Tenant's

`identity/0070_remote_reads_same_tenant` (after `identity/0069_decision_coalescing_indexes`) adds `same_tenant boolean NOT NULL DEFAULT false` to
`authorization_run_remote_reads`; `identity/0071_remote_reads_same_tenant_state` is its ORM state.
A row written before it is treated as another Tenant's, which keeps asking that Node (the stricter
check), so nothing needs backfilling. Rollback drops the column. A read of an Agent on a Node of
the reader's own Tenant is then decided by `registry.read` and `federation.discover` alone (#769).

## Merged Node lifetime and Auth histories

`identity/0066_node_auth_history_merge` joins the Common Auth origin binding,
remote terminal receipts and task source lifetime histories.
`execution/0105_node_lifetime_merge` joins Node cancellation jobs with Session
Area lifetime state. `knowledge/0050_recovery_lifetime_merge` joins Home ledger
recovery eligibility and attempt evidence with remote-read source lifetimes.
Each is an empty state-only migration that joins its listed histories. The
renumbered Node chains also follow the provider and semantic image histories,
leaving one leaf each for Identity, Execution and Knowledge.

`knowledge/0051_recorded_memory` permits automatically recorded facts and
observations without marking them as awaiting human verification.
`knowledge/0052_memory_sharing_scope` stores the Tenant Administrator's
revisioned Workspace or Tenant-Agent choice and enforces Tenant row isolation.
`knowledge/0053_memory_journal_proofs` retains Research identities from
admitted Journal ranges independently of their content, with Tenant isolation.

`execution/0108_node_preview_merge` joins `execution/0107_node_plugin_merge`
with the Live preview, Safety Stop, Lease Recovery and Harness Contract history
ending in `execution/0083_harness_contract_state`.
`federation/0021_node_preview_origin_merge` joins Node registration recovery
ownership with `federation/0013_registered_preview_origin`. Both are empty
state-only migrations; existing schema changes and rollback guards remain intact.
Federation retains its pre-existing separate `0007_model_state` leaf alongside
`0021_node_preview_origin_merge`.

`identity/0067_scratch_member_policy` uses a Reinhardt Query-generated data asset to add `scratch.create` only to unchanged default member policies. It opens Deployment Scope before updating Tenant policy bundles and increments their revisions. Its reverse is a no-op: later policy edits cannot be distinguished safely from the migrated grant, so rollback preserves them. `migrationseeds` checks both Query-generated assets for drift.

`identity/0072_remote_execution_activation` adds the nullable `authorization_remote_execution.activated_at` (#772). The Home sets it after the receiving Node's activation response matched, so a binding left behind by a refused activation is not read as a Run that started. One Reinhardt `AddColumn` carries both the table and the model state; nothing is backfilled, because nothing is deployed. A binding counts as live only while its `task_revision` equals the Task's revision, so a Task reopened after its remote Run ended is an Unassigned Task again.

`identity/0077_provider_credential_origin` adds `provider_credentials.key_origin` (#892): `authorization`, `pasted` or `host_access`, saying how the pinned Key Material arrived. A Reinhardt `AddColumn` with the default `'authorization'` fills existing rows, which all came from Provider Authorization, and an `AlterColumn` then drops the default so every write names its origin.

`identity/0080_schedule_member_policy` adds `schedule.create` (#557) to unchanged default member policies with a Reinhardt Query-generated data asset, as `identity/0067_scratch_member_policy` added `scratch.create`. It opens Deployment Scope, increments the revisions of the bundles it changes, and leaves custom member policies alone. Its reverse is a no-op for the same reason as 0067's. Both builders pin the member policy as it stood then (`duty_policy_backfill::member_policy_after`: no Thread actions, no `subnode.create`, and `schedule.create` rather than `duty.create`), so later grants and renames do not change their assets; `migrationseeds` checks both.

`execution/0145_stints` and `0146_stints_row_level_security` add `stints` (#1009, ADR 0141): one row per Agent's awake stretch on a Task, with the Agent version, Node, start, end and why it ended. A trigger on `runs` opens a Stint when the Run becomes ready or starts working and none is open, and ends it when the Run enters any wait but failure delivery (the reason is the wait's name) or reaches a terminal phase; a partial unique index keeps one open Stint per Run. `inference_attempts.stint_id` is filled by a trigger from the open Stint. Reinhardt has no trigger operation, so the functions and triggers are the documented raw-SQL exception. 0146 is the rendered Tenant-owned row-level policy asset. Stints go with their Run on Node purge.

`execution/0152_stint_leases` adds `stints.lease_owner` (the last holder's claim token, kept after it releases the lease) and `stints.lease_recoveries` (integer, 0 by default) with typed `AddColumn`s, and replaces the body of `aidash_stint_transition` (#1009, ADR 0141 amendment of 2026-11-20). The trigger now also fires on `control` and `lease_owner`: a claim whose token replaces one that was never released counts a Lease Recovery in the open Stint; a pause (`control = 'PAUSED'`, by a person, a Budget set to "stop" or a Safety Stop) ends the Stint with reason `paused` and opens none while paused; only an `ACTIVE` execution opens one, so a resume opens the next Stint and a paused execution that is then cancelled opens none. Replacing a PL/pgSQL function and re-creating its trigger have no typed Reinhardt operation, so the function and trigger are the documented raw-SQL exception; the reverse restores the 0145 body and trigger before the typed reverse drops the columns. Nothing is backfilled, because nothing is deployed: open Stints of executions paused before this migration stay open until their next transition.

`execution/0143_subnode_caps_removed` and `0144_subnode_caps_removed_state` drop `subnode_limits.members_per_subnode`, `subnode_limits.subnodes_per_run` and their range check (#1012, ADR 0143): Subnodes nest and are no longer capped per Run or in members. Only `remote_runs_may_create` remains, which nothing reads since the Federation tool lists took over the receiving Tenant's consent (ADR 0139). The reverse restores both columns with their former defaults (5 and 3) and the range check.

`identity/0091_standing_instructions`, `0092_standing_instructions_row_level_security` and `0093_standing_instructions_state` add `tenant_instructions` (one per Tenant) and `node_instructions` (one per Node, foreign key to `nodes`) for #1010: the text, at most 16,384 bytes (PostgreSQL text cannot hold NUL; the application refuses it first), a positive revision for optimistic updates, and who changed it when. 0092 is the rendered Tenant-owned row-level policy asset; 0093 records the ORM state. Node Instructions go with their Node on purge.

`identity/0094_tenant_execution_settings`, `0095_tenant_execution_settings_row_level_security` and `0096_tenant_execution_settings_state` add `tenant_execution_settings` for #1009: the Tenant's Lease Recovery limit (1 to 20; a Tenant with no row uses 5), a positive revision for optimistic updates, and who changed it when. 0095 is the rendered Tenant-owned row-level policy asset; 0096 records the ORM state.

`identity/0081_scheduled_executions` adds `authorization_execution.scheduled` (#557, ADR 0134), false by default. The scheduler sets it on the Run a tick starts, and every admission by a Run that carries it marks the admitted Run too, whatever Task it delegates, so no Run descended from a Schedule registers or changes Schedules. One Reinhardt `AddColumn` carries both the table and the model state; nothing is backfilled, because nothing is deployed.

`execution/0132_generation_scheduled` adds `generation_requests.scheduled` (#557, ADR 0134), false by default. A generation request made by a Run that carries the mark above carries it too, and the Run its generated Agent is delegated takes it on, so `task_assign` cannot lead out of a Schedule either. One Reinhardt `AddColumn` carries both the table and the model state.

`workspaces/0029_schedules` creates `schedules`, `schedule_ticks` and `schedule_limits` with typed operations (#557, ADR 0134). A Schedule belongs to one Workspace through `(tenant, workspace_id)` and is deleted with it; its ticks go with it. `schedules_due` is the partial index the scheduler of every replica reads, and `schedule_ticks_slot_key` is the unique key `(schedule_id, scheduled_at)` of scheduled ticks that keeps a scheduled time to one Task across restarts and replicas ("Run now" ticks, which carry `started_by`, are outside it). Checks keep a halt's reason, its time and a successor consistent. `halt_reason` keeps a stop's reason in words, and `creation_key` with `created_by_run_id` (unique in `schedules_creation_key`) lets an Agent's retried tool call find the Schedule its first call registered. `workspaces/0030_schedules_row_level_security` enforces the forced Tenant policy on the three tables with the rendered policy template, and `workspaces/0031_schedules_model_state` is the generated state-only checkpoint.

`workspaces/0032_duties` turns Schedules into Duties (#1011, ADR 0142) with typed operations: `schedules` and `schedule_ticks` become `duties` and `duty_ticks`, `registrant` becomes `requester`, `request` becomes `mission`, `schedule_id` becomes `duty_id`, a Duty gains `procedure` and `pause_after_failures` (3 for every existing Duty; 0 never pauses it), and `trigger` may be null for a Duty without a time trigger. Index and key names keep their former prefixes. `workspaces/0033_duty_checks` replaces the halt, successor and trigger checks (`requester_left` replaces `registrant_left`, and the minimum-interval halt is gone with the minimum itself, #1012), bounds `pause_after_failures` to 0–1000, rewrites the stored halts with the Reinhardt Query output of `workspaces::services::duty_halt_backfill` (a Duty stopped by the minimum interval is paused), and drops `schedule_limits`, whose forced row-level policy a typed `DropTable` cannot drop or restore. `workspaces/0034_duties_state` records the dropped table in the ORM state.

`workspaces/0035_duty_triggers`, `0036_duty_triggers_row_level_security` and `0037_duty_triggers_state` add the Duty Triggers other than the clock (#1011, ADR 0142): `duty_triggers` (a webhook, or another Duty's Task ending, named by `source_duty_id`; a check keeps the two kinds apart and a Duty from waking on itself), `duty_events` (each event's payload as JSONB of at most 1 MiB, what it did and the Task or Run it reached; they go with their Duty) and `duty_bookings` (a Run's booking of the next event of a trigger, unique per trigger and Run, deleted with its trigger). Keys, checks and indexes are database-only in 0035; 0036 is the rendered Tenant-owned row-level policy asset; 0037 is the generated ORM state. No signing secret is stored: a webhook's secret is derived from the Deployment's API token.

`identity/0097_unscheduled_executions` and `execution/0147_unscheduled_generations` drop the `scheduled` marks of 0081 and 0132: a Run a Duty started may set up Duties like any other (#1012). `identity/0098_duty_member_policy` renames `schedule.create` and `schedule.administer` to `duty.create` and `duty.administer` in every stored policy and gives the unchanged default member policy `subnode.create` (#1012); its assets are the Reinhardt Query output of `identity::services::duty_actions_backfill`. The rename leaves `duty.create` where `schedule.create` stood in the sorted action list, and JSONB array equality is ordered, so the default policy is recognized by containment both ways (as a set), not by `=`. `registry/0078_duty_tools` admits the `core.duties@1` builtins `duty_create`, `duty_list`, `duty_update` and `duty_delete`, judged exactly as the Schedule tools they replace, and lets an Agent remove them from its defaults; its rollback refuses with SQLSTATE `55000` while stored definitions use them.

`identity/0099_task_origin_federated` adds `authorization_task_origins.federated`. `insert_origin` records whether the creating chain passed through another Node or can no longer be proven Local, so admission reads one row instead of walking a chain that no longer has a length cap (#1012). Aidash is undeployed, so existing origins read as Local until recreated.

`workspaces/0043_duty_trigger_from_node` adds the nullable `duty_triggers.from_node` (in the ORM model) and `workspaces/0044_duty_trigger_node_event_check` (database-only) widens `duty_triggers_kind_check` to the `node_event` kind, an event another Node sends (#1013, ADR 0142): only that kind may name `from_node`, the one Node whose events it takes.

`identity/0100_budgets` creates `budgets` (one per Tenant, Node, Duty or person scope), `budget_notices` (the Soft Limit mail sent per window) and `budget_spend` (the spend ledger: one row per UTC day, Node, root person and Duty, the nil UUID for no Duty) (#1012, ADR 0143). The ledger has no key to Runs or Duties, so deleting a Duty or a Thread, or purging a Node, gives no money back to the Budgets that covered it. `identity/0101_budgets_row_level_security` enforces the Tenant row policy on all three. The tables are written and read with Reinhardt Query and have no ORM model. `workspaces/0038_task_duty` adds the database-only `tasks.duty_id`, set once when a Duty starts its Task and copied to every Task a Run of that Task creates, so a Duty's spend is charged without walking Task trees.

`registry/0079_workbench_input_bytes` raises the default Workbench test limits from 20,000 to 40,000 input bytes (`max_input_bytes`) and from 16,384 to 32,768 total tokens (`max_total_tokens`): the default tools a test declares, the Duty tools of #1011 and the longer `workspace_wait` included, no longer fit in 20,000. Stored Tenant limits keep their values.

`registry/0080_node_tools` admits the `core.nodes@1` builtins `node_create` and `node_delete` (#1012) and the `core.duties@1` builtin `duty_notify` (#1013), which an Agent binds explicitly. Their descriptors have the shape of the Duty tools and are judged by those rules. Its SQL replaces a PostgreSQL validation function, which Reinhardt migrations cannot express; the rollback refuses with SQLSTATE `55000` while stored definitions declare them.

`workspaces/0039_duty_scripts`, `0040_duty_scripts_row_level_security` and `0041_duty_scripts_state` add a Duty's Router and Watcher scripts (#1011, ADR 0142) with typed operations: `duties.router` and `duties.watcher` (JSONB, checked for a known language and a string source), `duties.watcher_next_at` with a partial index for due Watchers, `duty_events.router` (the Router's decision) and the outcomes `routing`, `dropped` and `acted`. `duty_script_versions` keeps every saved script with its author and time, and `duty_script_runs` is keyed on the Task a Duty started to run a script without a model: its frozen source, its stdin and when the Duty applied its outcome. Both are keyed on the Duty and cascade with it, with no `workspace_id`; their sources are at most 64 KiB. Keys, checks and indexes are database-only in 0039; 0040 is the rendered Tenant-owned row-level policy asset; 0041 is the generated ORM state.

`identity/0109_agent_created_nodes` (after `identity/0101_budgets_row_level_security`) lets an Agent's chain create and delete Nodes as its root person (#1012, ADR 0143). It adds the database-only `nodes.created_by_subject`, `created_by_run_id`, `created_by_task_id` and `creation_key`, which only an Agent-created Node (`created_by_kind` `agent`) sets: the `nodes_creator` check now admits `agent` and requires all four for it. The unique `nodes_creation_key` index lets a retried tool call find the Node its first call created, and `nodes_created_by_task` serves a flow's stop. The `node_deletions_state` check admits `deleted_by_kind` `agent`. The ORM model never sets the new columns; their writers and readers use Reinhardt Query. `workspaces/0047_duty_creating_task` (after `workspaces/0038_task_duty`) adds the database-only `duties.created_by_task_id`, the Task whose Run set the Duty up, with the `duties_created_by_task` index, so stopping a flow pauses the Duties its Runs set up; a successor taking a Duty over clears it. Existing rows stay empty and are found through `created_by_run_id`. Both use typed operations and reverse cleanly while no Agent-created Node or deletion exists.

`identity/0112_budget_lineage` (after `identity/0111_thread_member_policy`) creates the Tenant-owned `budget_lineage` table for nested Budgets (#1012 decision 33, ADR 0143): a Duty a Duty's Run creates, and a Node a Run on a Node creates, records every Duty or Node above it once, when it is created (`kind` `duty` or `node`, `child`, `ancestor`). A Duty or Node Budget then covers the work below it and counts its spend. Like the spend ledger, the lineage keeps no key to Duties or Nodes, so deleting a Duty or purging a Node gives no money back to the Budgets above it; Node purge keeps it. It is written and read with Reinhardt Query and has no ORM model. Its Tenant row policy is a SQL asset in the same migration, because Reinhardt migrations cannot express policies. It reverses cleanly; the lineage is lost.

`workspaces/0049_threads` dissolves the Workspace into Threads (#1008, ADR 0140). It depends on the leaf of every app whose history names the `workspaces` table (all but `marketplace` and `operations`). The table becomes `threads` (same ids) without `goal` and `state`, every `workspace_id` of the app becomes `thread_id`, `duties` gains `origin_thread_id` (the Thread a Duty was registered from; empty for existing Duties, which keep the Thread they were registered in as their own) and `threads` gains `deleted_at`. Reply threads go: Aidash is undeployed, so the migration **drops** them rather than converting them or refusing to run. `channel_threads` rows are deleted with the table, replies stay as flat messages of their Thread, and the columns that named a reply thread are dropped (`channel_message_context.thread_id` with its `channel_reply_lookup` index, `duties.thread_id`, `duty_ticks.thread_id`). The table drop, constraint and index renames and the dependency trigger body are SQL, which Reinhardt cannot express. `workspaces/0050_threads_state` removes `channel_threads` from the ORM state. `execution/0148_threads` renames the app's `workspace_id` columns, re-creates the function bodies that named them, and keys a Working Area on (Tenant, home Node, Thread, Agent, owner): `core_areas.thread_id` (a reply thread, conversation or Root Task) goes, Areas that differed only by it are merged into one per key (Reinhardt Query output of `workspaces::services::thread_backfill`): the survivor is the first active or running Area, else the first retained or recoverable one, else any, the newest first by its last admitted Run; the Runs, operations, objects, records, previews, message file versions and image publications that named a merged Area name the survivor, its merged Runs queued after the survivor's own; the merged Areas' manifests, retention holds and Live previews cascade, so files kept in a merged Area are dropped, and the Task to reply-thread map `core_task_sessions` is dropped; `execution/0149_threads_state` removes it from the ORM state. `identity/0110_threads` renames `authorization_workspaces` to `authorization_threads` and the app's `workspace_id` columns, and deletes every Thread Approval Mode (they named reply threads). `knowledge/0058_threads` and `federation/0030_threads` rename their `workspace_id` columns and function bodies (`federation/0030_threads` follows `federation/0029_run_only_tool_answers_state`). `identity/0111_thread_member_policy` renames `workspace.*` to `thread.*`, the `workspace` resource kind to `thread` and the `workspace_id` attribute (and its `/workspace_id` pointer) to `thread_id` in every stored policy; its assets are the Reinhardt Query output of `identity::services::thread_policy_backfill`. All of them reverse in schema only: reply threads and the Task map come back empty, each restored Workspace takes its title as its goal, each restored Working Area gets a fresh session id, and merged Areas and deleted Approval Modes stay gone.

`identity/0113_budget_notice_delivery` makes a Budget's Soft Limit notice recoverable (#1012). Pending notices store the spend that crossed the limit and an expiring delivery claim. Existing notices retain their timestamps. A successful SMTP delivery sets `sent_at`, and a window without SMTP is recorded as skipped. Reversal preserves sent notices and drops pending and skipped ones using a Reinhardt Query asset checked by `manage migrationseeds --check`.

`identity/0114_policy_revision_backfill` repairs the current authorization revision for each Tenant whose history row is missing (#1025). It copies the live document in Deployment Scope and preserves existing history on conflict. Superseded policy documents are unavailable and their gaps stay unfilled. The four member policy migrations now record every revision they advance, including on renames during rollback. Reinhardt Query builds the update and insert, with a PostgreSQL data-modifying CTE to pass the returned snapshots between them because Reinhardt cannot express that composition. `manage migrationseeds --check` checks the generated assets. Reversing 0114 preserves the history rows because authorization decisions can reference them.
`identity/0115_suspension_resume_refusal` adds a nullable field to the saved execution origin (#977). The periodic suspension resume pass uses it to recognize an unchanged refusal. The first refusal and its authorization decisions commit together.
`identity/0118_mcp_client_sign_in` adds the Deployment's own authorization server for MCP clients (#1207, ADR 0166). `mcp_authorization_requests` holds an authorization from the client's request through the person's consent to the code exchange, `mcp_sessions` names the client holding each MCP session, which is a native `dashboard_sessions` row like a Desktop session, and `mcp_refresh_credentials` keeps the rotating refresh tokens, each naming its successor once used. All three are Deployment-wide and cascade with their session. Typed operations express everything; reversing drops the three tables, which ends every MCP client sign-in.

`registry/0081_thread_tools` admits the `core.threads@1` builtins `thread_read`, `thread_observe`, `thread_search`, `thread_message` and `task_wait`, the default tools that replace the `core.workspace@1` ones (#1008), with exactly the rules of the tools they replace, and lets an Agent remove them from its defaults. The Workspace tools stay valid: saved Agent versions pin them. Its SQL replaces PostgreSQL validation functions, which Reinhardt migrations cannot express; the rollback refuses with SQLSTATE `55000` while stored definitions declare the Thread tools.

`registry/0082_thread_source_scope` lets the native memory Source validator (`aidash_native_context_before_sources`, behind `aidash_native_context_is_valid`) accept the scope `thread`, which Sources name since #1008, beside `participant` and `workspace` (stored versions, which Rust reads as the Thread). Nothing enforces that validator on stored rows: `registry_context_config` skips native configurations (no `schema_version`) since `registry/0015_binding_memory_merge`, and its only other caller, the `packages` check, went with that table in `registry/0026_remove_legacy_installations`. The migration only keeps the function consistent with what the code writes. The function body has no typed Reinhardt operation, so it is a reversible SQL asset copied from `registry/0067_optional_memory_roles` with the extra value; the reverse restores the 0067 body.

`registry/0083_keyless_openai_compatible` and `knowledge/0061_keyless_openai_compatible` (after `knowledge/0060_engine_job_error_detail`) move Keyless definitions to `provider: "openai_compatible"` (#1169), so a Keyless endpoint receives only OpenAI-compatible fields. Each first extends the provider allowlist of the current CHECK read from the catalog (`registry_model_config` and `registry_embedding_config`; `semantic_indexes_revision`), which Reinhardt cannot express, so that DDL is SQL that raises when its anchor is missing. Each then rewrites stored rows without a grant with Reinhardt Query output checked by `migrationseeds` (`registry::services::keyless_provider_backfill`, `knowledge::services::keyless_embedding_backfill`): models on `openrouter` without `provider_credential` and `plan_connection`, and embeddings on `openrouter` or `openai` without `provider_credential`, in `registry`, `registry_requests` and the embedding of `semantic_indexes` specs. A Keyless model also loses its `provider_route` and an explicit `cache_mode`, which only an OpenRouter route can use. The `registry` rewrite runs in Deployment Scope with the Marketplace fence disabled, as in `registry/0054`; published Marketplace versions keep their original content, so an affected one needs republication. The reverse restores `openrouter` on models and `openai` on embeddings before narrowing the checks; it cannot restore the removed keys or which embeddings said `openrouter`.

`registry/0098_prune_definition_fields` through `0102_thread_target_kind_state` (Registry pruning, #1022) follow `registry/0097_remove_plugin_and_completion_limits`, so the Keyless rewrite, the optional Agent model and the limit removals see definitions before their pruned fields are removed and the pruning wraps the validators as they stand after them.
`registry/0096_model_config_keys` (after `registry/0095_browser_tools`) admits three ModelConfig keys that Registry validation already accepted but `registry_model_config` refused with a CheckViolation (#1242): `wire_api` (ADR 0103), `reasoning_passback` (#942) and `provider_max_output_tokens`. It adds the keys after `request_estimator` in the current allowlist read from `pg_get_constraintdef`, raising if the anchor is missing; a catalog-driven CHECK edit has no typed Reinhardt operation, so only that DDL is SQL. Typed checks then limit the values: `registry_model_wire_api` to `chat` or `responses`, `registry_model_reasoning_passback` to a boolean, and `registry_model_provider_max_output_tokens` to an integer from 1 to 4294967295 (each may also be `null`). Rollback refuses with SQLSTATE `55000` while any model Definition carries one of the keys, then removes exactly those allowlist entries.

`registry/0097_remove_plugin_and_completion_limits` (after
`registry/0096_model_config_keys`) removes the Agent Plugin and Completion
Check count ceilings from the Agent config validator. The repair allowance defaults to 3 and
accepts the full range of the Rust `u32` field.

`execution/0150_task_executions` retires the Run's table name (#1009, ADR 0141): `runs` becomes `task_executions`, the Task's execution record, with the same rows, policies and triggers. It depends on the migration of every app whose history names `runs` (`identity/0111_thread_member_policy`, `knowledge/0058_threads`, `federation/0030_threads` and `registry/0081_thread_tools`; the knowledge leaf `0059_threads_state` is state-only and names no table), so reversing one of them reverses this one first: their reverse guards and function bodies read `runs` by name. The `runs_*` keys, checks and indexes, and `activation_dependency_runs` and `dashboard_status_waiting_runs`, take `task_executions` names; renaming them, and re-creating the seven function bodies that name the table (`aidash_activation_trigger`, `aidash_request_activation`, `aidash_thread_task_activation`, `gate_legacy_run_message`, `gate_legacy_run_output`, `legacy_run_input_bridge` and federation's `gate_remote_task_terminal`), are SQL, which Reinhardt cannot express. The ORM names an enum-domain check after its table, so the physical `control_source` check is dropped and added as `task_executions_control_source_model_enum_check` with typed operations, and `execution/0151_task_executions_state` does the same in ORM state for the `phase` and `control` checks, which exist physically as `task_executions_phase_check` and `task_executions_control_check`. Stored event kinds `run.*` become `execution.*` in Deployment Scope; the update is Reinhardt Query output from `execution::services::execution_event_backfill`, checked by `migrationseeds`, and its reverse turns every `execution.*` kind back into `run.*`. Kept on purpose: the `run_id` columns of other tables, their foreign-key names, the `run_*` table names, the trigger names (`gate_legacy_run_worker`, `aidash_run_control_provenance`, `aidash_stint_transition`), the policy actions `run.read`, `run.message`, `run.control`, `run.decline_call` and `run.finish`, and the resource kind `run` are internal names, like the Rust types (`Run`, `RunRecord`, ...). Only `events` rows are rewritten: digested records such as Context Journal entries keep whatever they quoted.

`execution/0153_area_queue_sleep` (after `execution/0152_stint_leases`) lets an execution hold its Working Area's queue only while it is awake (#1008, ADR 0140 amendment of 2026-11-20). `core_runs.asleep` (typed `AddColumn`, default `false`) marks an execution that sleeps in a wait that ends its Stint (every wait but failure delivery, the rule `aidash_stint_transition` follows) or is paused, once no worker holds it: the executions queued behind it run meanwhile, and the lease puts it back at the tail of the queue when it wakes. Existing executions are marked in Deployment Scope by Reinhardt Query output from `execution::services::area_queue_sleep_backfill`, checked by `migrationseeds`. The backfill and trigger both use `aidash_area_queue_should_sleep` to decide which execution states yield the queue. The eligibility function, the trigger `aidash_area_queue_sleep` on `task_executions` that sets the mark, the function `aidash_area_queue_release` that notifies the executions no awake one precedes any longer, and the re-created `aidash_activation_trigger` that calls it when an execution ends are the documented raw-SQL exception: Reinhardt has no operation for a function body or a trigger. Reversal restores 0150's activation trigger and drops the mark, so every execution queues behind the first of its Area that has not ended, as before.

`execution/0154_worker_stints` opens Stints at authorized worker entry. A lease acquired while a Run is waiting for its Working Area creates no Stint. The SQL replaces the trigger function that tracks lease holders and ends Stints, including a Stint already open when its Run has to queue. Reinhardt has no typed operation for a PostgreSQL function body. Reversal restores the phase-based trigger from `execution/0152_stint_leases`.

`execution/0155_model_calls` (after `execution/0154_worker_stints`) adds
prompt-free Model Calls and their links to Compaction Attempts, Inference
Attempts and Usage Records (#1068, ADR 0144). A recorded call names a Tenant
and Node and may name a Stint of the same Tenant and Run. The insert trigger
associates a step with its open Stint and requires exactly one owner on each
new Inference Attempt and Usage Record. Rows from older versions may lack
attribution and remain readable. Reinhardt has no typed operation for the
ownership trigger or Tenant policy, and its PostgreSQL migration renderer
omits changes in column nullability. The SQL assets therefore implement
those three changes. `execution/0156_model_call_state` records the optional
Run relation and Model Call ID in the Usage Record model state. Rollback
requires background Usage Records to be cleared before restoring the
required Run relation.

`execution/0164_model_call_recovery` follows `execution/0163_scope_host_debit_state`.
It adds retry keys for logical Model Calls, recovery deadlines for auxiliary
Inference Attempts and a marker to consume late provider reports once. A partial
unique index scopes summary and MCP sampling retry keys to a Tenant, Run and
purpose. This migration uses typed database-only operations. The existing
purpose constraint already excludes local media validation.

`execution/0157_stdio_session_recheck` adds a nullable stdio session registration and its partial index to Task executions. `execution/0160_stdio_session_model_state` records the column in the ORM migration state. The registration keeps a potentially live session in Read Recheck across a server restart and is cleared after the Runner confirms termination. The migration leaves existing rows null. Roll out the matching Runner helper image so the standard Execution Pod replacement ends stdio sessions from before registration was available.
`execution/0161_generation_subnode_cleanup` adds the database-only
`generation_requests.subnode_cleanup_at` and a partial index for pending work.
Retirement sets the timestamp in its transaction. The generation worker clears
it after checking the retired version's Subnodes or reschedules it if cleanup
fails.

`workspaces/0019_scratch_spaces` adds Node-owned Scratch Spaces, their Tenant-scoped settings, and membership. Composite foreign keys keep each child and its parent in the same Tenant. `0020_scratch_spaces_row_level_security` applies the standard Tenant row policies. Reinhardt has no row-policy migration operation, so this migration uses the reversible policy SQL template. `0021_conversation_scratch_space` fixes each conversation to one Scratch Space in the same Tenant. `0022_scratch_space_model_state` records the ORM relationship state without changing the database-enforced constraints. The Query-generated `migrationseeds` assets backfill conversations before enforcing the binding. `0024_workspace_scratch_space` moves Run resolution to Workspace bindings, creating a dedicated space for each Workspace. It recovers the starter from Workspace ownership, a conversation, or the earliest Task. `0025_scratch_workspace_model_state` records the ORM relationship without changing the physical foreign key. A cleared space retains a tombstone while conversations still reference it; runtime reclamation is delivered separately.

`execution/0094_subnodes`, `0095_subnodes_row_level_security`, and
`0096_subnodes_state` create the Run-scoped Subnode tables, enforce Tenant
row policies, and record their model state after `0089_remove_agent_cluster`.

`registry/0060_subnode_provider` (after `registry/0059_reference_image_byte_state`) extends the PostgreSQL built-in Tool descriptor
validator with the six `core.subnodes@1` operations (#660). Its reversible
`RunSQL` replaces the PostgreSQL function body because Reinhardt migrations
cannot express PL/pgSQL function definitions. Rolling back restores the
previous descriptor contract; existing Subnode descriptors then cannot be
rewritten until the migration is reapplied.

`registry/0065_agent_default_removals` admits `connection_request` as a removable default and rejects the removed `compaction` default. Its SQL replaces a PostgreSQL validation function that Reinhardt cannot express; reversal refuses definitions or Runs that rely on the new removal.

`execution/0123_remove_compaction_decision_storage` removes the compaction-only decision state and outcome tables; `0124_remove_compaction_decision_storage_state` updates the model state. Decision Attempts and approval Evidence remain.

`execution/0125_remove_generated_compaction` removes generated-chain Decider usage and its obsolete counters; `0126_remove_generated_compaction_state` updates the model state. Its SQL drops the usage table's statement trigger and row policy, which Reinhardt migrations cannot express, and drops the table itself because a typed `DropTable` would reverse the historical composite primary key as two separate keys; the reverse SQL recreates the original key.

`execution/0127_remove_generated_summary` removes the generated Summary Stage allowance, its counters and the `generation_summary_usage` journal; `0128_remove_generated_summary_state` updates the model state. Its raw SQL has the same two reasons as 0125: the statement trigger and row policy have no typed operation, and the table drop must reverse to the original composite primary key. The Embedding allowance remains.

`knowledge/0054_memory_constraint_state` keeps database-only memory checks and Tenant foreign keys out of model migration state while retaining the constraints in PostgreSQL.

`registry/0066_native_context_recovery` replaces the Agent bindings validation function so a `context_policy` may carry the native recovery fields and a `summary` object that names no model of its own (it is validated with the Agent's model). Its SQL keeps the previous function body and delegates to it; PostgreSQL function bodies are DDL that Reinhardt migrations cannot express. Reversal refuses while definitions use the new policy fields.

`registry/0068_reject_new_compaction_deciders` adds a `NOT VALID` check that preserves existing compaction Decider rows while rejecting new or updated ones. PostgreSQL `NOT VALID` constraint DDL is expressed as raw SQL because Reinhardt does not provide it.

`identity/0073_invitation_direct_join` stores the issuer Mapping or bearer fingerprint and direct-join choice on Invitations and records approved groups in administration history. Existing Invitations retain the pending-request behavior. `identity/0074_invitation_notification_index` indexes the Tenant and action with the event time for the bounded notification feed.

`identity/0078_bootstrap_reservations` records each Tenant reservation source and adds a Deployment-wide Host Access email reservation for the first sign-in. It allows one Demo and one Host Access reservation per Tenant and email, and extends the Tenant and Node creator checks to accept `host_access`; `identity/0079_bootstrap_reservations_state` records the new field and table in ORM state, keeping physical checks out of that state. Rollback removes pending Deployment Administrator reservations and the reservation source column, and refuses while Tenant or Node records name Host Access as their creator or when Demo and Host Access reservations share an address in a Tenant.

`workspaces/0028_attachment_description` adds the nullable `channel_attachments.description` (#622 part 2): the Image Description that the person or Agent who posted an image wrote for it. One Reinhardt `AddColumn` carries both the table and the model state. Nothing is backfilled; an image posted earlier has no description until its poster writes one. Thread Attachment images are indexed in the existing `semantic_entries` under the key `attachment-image:<attachment id>`, so no knowledge table changes.

`registry/0072_remove_agent_external_service_draft_bindings` (after `registry/0071_execution_pod_tools`) removes `external_service` Bindings from Agent drafts (#738): External services are made available to a Scratch Space only, and an Agent no longer binds one. Rewriting a JSON array inside `agent_drafts.entry` is a one-time data change that stays SQL instead of a Reinhardt Query-generated asset: Reinhardt Query's FROM sources are tables and subqueries only, so it cannot express `jsonb_array_elements(...) WITH ORDINALITY AS item(binding, ordinal)`, and its function calls take plain arguments, so `jsonb_agg` cannot carry the `ORDER BY` that keeps the remaining Bindings in order. Reversal leaves the drafts as they are. Registered Agent versions are immutable and digest-pinned: they keep the Binding, which Run start, Approval Review and Marketplace publication leave out. The Binding contract function is not changed, so an imported older definition still inserts; new registrations are refused by the application.

`knowledge/0055_attachment_images` (after `0054_memory_constraint_state`) widens the `semantic_entries_counters` CHECK so a semantic entry may name a Thread Attachment image: `{"kind":"attachment_image","message_id":…,"attachment_id":…}` with exactly those keys and UUID strings (#622 part 2). Reinhardt can only replace a named CHECK by dropping and re-adding it, so the migration repeats the `0041_working_images` expression and adds one alternative. It is database-only, like `0041`. Rolling back fails while any attachment image entry remains.

`registry/0070_remove_package_index_draft_bindings` (after `registry/0069_schedule_tools`) removes every Binding to the removed package indexes `core.npm` and `core.pypi` (#745): in Agent drafts, in registered Agent versions (`config.bindings` and the normalized copy in `binding_normalization.bindings`, so the saved normalization still matches) and in registration requests. Like `registry/0054`, it rewrites Marketplace copies with the Marketplace writer fence disabled inside its transaction, and the reference tables follow through their triggers. Removing elements from a JSON array inside a column needs `jsonb_array_elements ... WITH ORDINALITY` and `jsonb_agg`, which Reinhardt Query cannot express, so this one-time data change is SQL. A rewritten Agent version has a new definition digest, so a Run snapshot, Marketplace version or Federation pin taken before the migration no longer matches it; nothing is deployed, and Agents that bound the indexes start again instead of being refused for the deleted Catalog Approval. The `core.npm` and `core.pypi` definition rows stay, unbound and unapproved. Reversal does not restore the Bindings.

`registry/0071_execution_pod_tools` admits the built-in descriptors of the Execution Pod groups (#745): `file_save`, `file_remove` and `file_copy` of `core.scratch@1`, `process_list`, `process_log` and `process_stop` of `core.processes@1`, and `mcp_stdio` of `core.mcp_stdio@1`, all Sandboxed and without a lifecycle. Without it every Tenant creation fails the `registry_tool_config` check. Its SQL keeps the previous function body and delegates to it; PostgreSQL function bodies are DDL that Reinhardt migrations cannot express. Reversal refuses while definitions use these providers.

`identity/0082_remove_package_index_approvals` (after `identity/0081_scheduled_executions`) deletes the Catalog Approvals of `core.npm` and `core.pypi` (#745). Its SQL is rendered by the Reinhardt Query builder in `identity::services::package_index_approvals` and checked by `manage migrationseeds --check`; reversal does not restore the approvals.

`execution/0133_egress_run_revocations` (after `execution/0132_generation_scheduled`) records revoked Runs and adds Run attribution and timing to scope connections. `0134_egress_run_revocations_rls` adds the key to the Tenant root and the forced Tenant policy; raw SQL is required because Reinhardt migrations do not express row-level policies. `execution/0135_agent_plugin_data` is database-only and creates `agent_plugin_data`, the saved `${PLUGIN_DATA}` of an Agent Plugin per Tenant, Scratch Space and Agent, with its Tenant key, owner key, bounds check and a cascading key to `workspaces` `scratch_spaces`; `0136_agent_plugin_data_rls` adds its forced Tenant policy in raw SQL for the same reason, and `0137_agent_plugin_data_state` is its state-only checkpoint.

`execution/0138_remove_legacy_egress_tokens` (after `execution/0137_agent_plugin_data_state`) drops the `egress_budgets` and `egress_sessions` tables, the `egress_requests.session_id` and `operation_id` columns and the `core_live_previews.egress_expires_at` column (#738): External services are reached only through the Execution Pod proxy, so operation tokens, per-operation budgets and Live preview session tokens are gone. `egress_requests.operation_id` and its key to `core_operations` go too: a record names only its Run, and Node purge follows that Run. `0139_remove_legacy_egress_tokens_state` updates the model state. Dependent keys, indexes and the `egress_counters` check are dropped with typed operations first, so reversal restores them; the table drops reverse to the historical schema with the original `created_at` default. Raw SQL is needed only for the two row-level policies, which Reinhardt migrations cannot express; the backward asset restores them after the tables return. Reversal restores empty tables.

`execution/0140_live_preview_unconfirmed` (after `execution/0139_remove_legacy_egress_tokens_state`) adds `core_live_previews.unconfirmed_since`. While a Node on the Run's chain does not answer the Read Recheck, the column holds since when, and the Preview gateway answers `503` instead of serving (#906, ADR 0129). It is a plain typed column addition with no raw SQL.

`identity/0083_data_protection_switches` follows ADR 0137 (#962, #963): it renames the Standard level to `no_restriction`, admits `safety_retention`, drops `model_call_zdr` and `plan_connection_exempt`, and adds the Tenant switches `forbid_plan_connections` and `forbid_keyless_endpoints` to the current policy and its history. Rewriting stored policies is data: both directions are Reinhardt Query output from `identity::services::data_protection_backfill`, materialized and checked by `migrationseeds`, and run in the Deployment Scope. A Tenant that never saved a policy read as Standard, so it first gets that policy as a row; it then becomes No Restriction like every other Standard Tenant instead of reading as a new Tenant's No Training (#963 decision 5). A Tenant that had turned the Plan Connection exemption off above Standard starts with Plan Connections forbidden. Rolling back maps Safety Retention to Zero Data Retention and keeps the added rows, which then hold the former default. `identity/0084_data_protection_switches_state` records the column changes in ORM state.

ADR 0138 (#987, #962) removes the Research category; page reading (`research.page@1`, operation `fetch`) stays as an ordinary tool. `execution/0141_remove_research` deletes the Web disclosure approval records (`core_records` of kind `disclosure`) together with their approval observations and the observation population rows of the removed `web_search` and `page_reading` kinds, which reports can no longer decode; those deletes are Reinhardt Query output from `execution::services::research_record_cleanup`, checked by `migrationseeds`. It then drops `research_attempts`, `research_sources`, `research_snapshots`, `research_fragments`, `research_originals`, `research_page_images`, `research_journal_results`, `research_revocations` and `research_account_terminations`. Their row policies, composite keys and partial indexes have no typed drop that reverses to the original schema, so the drop is SQL and the reverse SQL recreates the tables, empty, from the schema after `execution/0132`; the deleted rows and approval records are not restored. A Run still waiting on a Web disclosure approval cannot resume and needs cancelling. `execution/0142_remove_research_state` records the dropped tables in ORM state. `identity/0085_remove_research_approvals` deletes Approval Rules of the `web_search` and `page_reading` kinds, narrows `identity_approval_rules_values` to `tool_call`, `outbound` and `generation`, and deletes the Catalog Approvals of the removed definitions (Brave search, page find and view, every fixture operation and the Brave and fixture bundles); the deletes are Reinhardt Query output from `identity::services::research_approval_cleanup`, checked by `migrationseeds`. Rollback restores the wider check but not the deleted rows. `identity/0086_remove_tenant_retention_rules` drops `tenant_retention_rules` and `tenant_retention_rule_history`, which only set how long Document snapshots were kept; its reverse SQL recreates them, empty, and `identity/0087_remove_tenant_retention_rules_state` records the drop in ORM state. `knowledge/0056_journal_proofs_without_research` drops `memory_journal_proofs.research` and the part of `memory_journal_proofs_valid` that names it; rollback restores the column as an empty array. `knowledge/0057_journal_proofs_without_research_state` records it in ORM state. `registry/0074_remove_research_providers` wraps `aidash_descriptor_is_valid` so that among `research.*` providers it admits only `('research.page@1', 'fetch', 'research')`, keeping the earlier body as `aidash_descriptor_before_research_0070`, and removes draft Bindings to the removed definitions. That draft rewrite is the one handwritten DML of this change: keeping the remaining Bindings in order needs `jsonb_array_elements(...) WITH ORDINALITY` in FROM and `jsonb_agg(... ORDER BY ...)`, and Reinhardt Query has neither a set-returning table function in FROM nor an ordered aggregate. Following #952, the removed definitions keep their registry rows so pinned Agent versions still resolve; the registry checks are NOT VALID, so they are not rechecked. Page reading's definitions moved to 2.0.0 and need a fresh Catalog Approval; Catalog Approvals and Bindings of page reading 1.x stay and name the old definitions. Rollback restores the wider descriptor contract.

`identity/0088_approval_carry_over` (after `identity/0087_remove_tenant_retention_rules_state`) adds carry-over, scope and nullable source version and
approver columns to Catalog Approvals and their history. Existing rows are Node-scoped and do not
carry. `identity/0089_approval_carry_over_state` records the corresponding ORM state; the
physical `scope` default is retained for existing write paths.

`workspaces/0060_duty_template` (after `workspaces/0050_threads_state`) adds the nullable JSONB `duties.template` (in the ORM model): the Marketplace Duty template version a Duty was installed from (#1011 D4), its version key, Node, owner Tenant, package and version, and the install request's idempotency key, so a later version can be offered as an update and a retried install returns the same Duty. `workspaces/0061_duty_template_check` (database-only) checks that it is an object naming those five strings. Both use typed operations; existing Duties stay empty. Duty templates themselves are ordinary `marketplace_versions` rows of kind `duty_template`, so the Marketplace app has no migration.

`workspaces/0062_task_duty_script` (after `workspaces/0061_duty_template_check`) adds the database-only `tasks.duty_script` (boolean, default false), which a Duty sets on the Task it starts to run its Router or Watcher (#1011). The Task's `duty_script_runs` row goes with its Duty; the flag stays, so the harness fails that Task's Run instead of asking a model on its stub description. Deleting a Duty also cancels the Runs of its unsettled script Tasks. The ORM model never sets the column; its writer and reader use Reinhardt Query. `workspaces/0063_duty_deliveries` creates `duty_deliveries`, the webhook deliveries a Duty Trigger accepted, so a signed request sent again starts nothing: the SHA-256 of the body (which the signature covers), the sender's delivery id when it names one (`X-GitHub-Delivery`, `X-Aidash-Delivery` or `X-Request-Id`), the event the delivery recorded and when. Two unique keys, `(tenant, trigger_id, digest)` and a partial one on `(tenant, trigger_id, delivery_id)`, back the check the delivery makes under its Duty's row lock; a repeat is answered with the first event's receipt. Rows cascade with their Duty and trigger, and the scheduler pass forgets them after seven days (`duty_deliveries_received`). The table is written and read with Reinhardt Query and has no ORM model; `workspaces/0064_duty_deliveries_row_level_security` is the rendered Tenant-owned row-level policy asset. All three reverse cleanly.

`workspaces/0065_duty_pending_events` adds a Tenant-scoped outbox for Watcher output and Duty completion triggers (#1011). Pending events commit with script or tick settlement. The scheduler retries delivery and removes each row in the same transaction as the event receipt and any Task changes. Pending rows cascade with their receiving Duty or trigger. PostgreSQL row-level security uses SQL assets because Reinhardt cannot express row policies.

`workspaces/0066_deleted_duty_flow_ancestry` adds the database-only `tasks.deleted_duty_parent_id`. Deleting an Agent-created Duty copies its creating Task ID to the Tasks that outlive it. Flow traversal follows that link across Threads in both directions. Reversing the typed operations removes the preserved links and their index.

`workspaces/0067_task_duty_start` adds the optional `tasks.started_by_duty` field (#990). It records the Duty that started the Task automatically and remains available after the Duty is deleted. The Query-backed migration assets recover provenance from existing automatic ticks and script Tasks and copy it into their stored Task events. Reversal removes the event field and drops the column.

`execution/0168_activation_stream_model_state` follows the activation stream
position migration (#1203). It removes `activation_published` only from the
logical ORM state; PostgreSQL retains the composite partial index for pending,
published activations. The ORM does not declare this physical lookup index, so
`makemigrations --check --dry-run` must not propose dropping it.

`execution/0169_auxiliary_dispatch_deployment` records the dispatching
Deployment on new auxiliary Usage Records. Recovery scopes attributed rows
to that Deployment. Earlier Usage Records have no attribution and remain
eligible for deadline-based recovery under their original single-Deployment
database ownership. Recover those rows before sharing a database across
Deployments.

`knowledge/0063_deletion_marks` (after `knowledge/0062_thread_index_fallback`) adds Built-in Memory deletion marks, the tombstone's removal cause and quote, recalled revision source references, and the local and Home-side queues for platform notices. Existing Units and reads retain their earlier behavior until a new deletion or read records the new fields.

`knowledge/0064_memory_read_source_lifetime` drops the database-only foreign key from local Run reads to Unit identities. Read provenance can outlive a physically removed Unit. Rolling back requires every retained read to refer to an existing Unit.

`registry/0084_setting_request_descriptor` admits the Tenant Configurator's `core.human@1` Setting Request descriptor under the Human Request descriptor rules. Its reversible SQL updates the PostgreSQL validation function, whose body has no typed Reinhardt operation.

`registry/0085_configurator_tools` admits the `core.configurator@1` provider for the Tenant Configurator. Its PostgreSQL descriptor validation function requires raw DDL. Rollback refuses while a definition uses the provider.

Issue #1154 adds three migrations. `registry/0084_optional_agent_model` lets an Agent defer its model choice to Task start and omits the corresponding foreign key row. `workspaces/0068_task_models` records the selected model version and reasoning effort as nullable JSONB on Tasks and Duties. `identity/0119_model_approval_scope` materializes each model approval on every live Node in its Tenant and records each revision in the approval history. When old Node decisions differ, enabled consent takes precedence and the source Node name breaks ties. Agent subjects in a restriction are translated to the target Node. Reversal retains the recorded consent history.

`registry/0086_configurator_review_tool` extends the descriptor validator with the Configurator’s closure approval operation.

`registry/0087_configurator_scratch_tool` admits the Configurator's Scratch Space settings operation. Reversal requires removing definitions that use it.

Issue #1155 adds `identity/0120_oauth_client_provider` for the optional registered provider endpoints, resource and scopes on an OAuth Client. Existing clients continue to use discovery.

Issue #1182 adds `execution/0185_handover_previews` and `0186_handover_previews_state` for Browser Handover screens (ADR 0163). A `handover` Preview row names its human request, the Execution Pod's address and the handover port the Preview gateway forwards to; the human request kind list gains `BROWSER_HANDOVER`. The replaced check constraints use Reinhardt Query constraint operations.

Issue #1183 adds `identity/0124_site_signins` for Saved Site Sign-ins (ADR 0164): one row per person, Tenant and site, whose value lives in the Secret Store. `identity/0125_site_signins_rls` adds the Tenant row-level security policy; PostgreSQL policies need raw DDL, as in the other `*_row_level_security` migrations. `identity/0126_site_signins_state` records the ORM state; the tenant reference and check stay database-only in 0124.

Issue #1181 adds `registry/0095_browser_tools`, which admits the Agent Browser's built-in `core.browser@1` tools in the descriptor validator by checking each pinned operation against the stdio group's Sandboxed descriptor. PostgreSQL validation function bodies need raw DDL; reversal refuses while a definition declares a browser tool.

`execution/0187_plugin_data_file_count` (after
`execution/0186_handover_previews_state`) removes the file count ceiling on saved plugin

Issue #1239 adds `execution/0225_task_execution_pods` and `0226_task_execution_pod_state` for Task placements, generation leases, immutable Space Base versions, and Stint checkpoints. The PostgreSQL row-level policies and the trigger that records a checkpoint when a Stint ends require raw DDL. The migration declares the tables, indexes and foreign keys through Reinhardt.

Issue #1240 adds `execution/0235_task_layer_fold` and `0236_task_layer_fold_state`. Each Task Layer pins its Space Base ancestor, inherited snapshot, pending child result and startup patch. These references and the cleanup receipts keep Fold, Stint reconciliation and offline pruning recoverable across server restarts.

Issue #1240 adds `execution/0237_completion_fold_leftovers` and its model state in `0238_completion_fold_leftovers_state`. A parent Task Layer can retain an immutable manifest of child changes and conflict versions after completion. Child results record the completion event sequence and whether a failed or cancelled parent left them for manual cleanup.

`workspaces/0074_task_outcome` records Agent-declared Task outcomes.
`workspaces/0076_task_directive_requirements` lets Task requirements carry the `corrects_deliverable` and `extract_external_agent_findings` directive objects (#1321); the database-only check replacement uses typed constraint operations.
`workspaces/0143_merge_topology_and_task_directive_requirements` joins the Topology history with `workspaces/0076_task_directive_requirements` and restores one combined `tasks_content` check admitting both `corrects_deliverable` and `extract_external_agent_findings` (#1289).
`execution/0239_completion_attachment_limits` adds Deployment and Tenant attachment limits.
`registry/0105_task_outcome_tool` adds the outcome operation to the descriptor validator.
The PostgreSQL function update requires raw DDL.

Issue #1210 adds `execution/0240_generation_actual_usage` and `0241_generation_actual_usage_state`, `knowledge/0069_actual_model_usage`, and `registry/0106_reply_room` and `0107_reply_room_state`. These migrations remove token reservation columns, require each registered model’s provider output maximum, and update the stored native memory policy validator. 0240/0241 and 0106/0107 split each physical change from its ORM state as 0185/0186 do for Browser Handover: the new `generation_budgets_used_tokens_check` and `registry_model_output_spec` checks stay database-only. `registry/0106_reply_room` rewrites each existing model’s `config.max_output_tokens` into `config.provider_max_output_tokens` before it adds `registry_model_output_spec`; Registry rows store no digest over `metadata`, so the rewrite needs no digest update.

`execution/0246_merge_topology_and_actual_usage` joins the conducted-execution
and actual-usage histories. The develop attachment-limit migration is shared.
The Topology migrations extend the registry and workspaces histories after
the shared Task outcome migrations.

`registry/0109_preinstalled_integrations` admits the Preinstalled tier for HTTP and MCP descriptors (#1359). PostgreSQL validation function bodies have no typed Reinhardt operation. The SQL delegates to the previous descriptor validator with the tier normalized for validation, preserving transport and lifecycle checks. Rollback refuses while any immutable definition uses the new tier.

`registry/0110_web_request_descriptor` validates the Web request provider using its Preinstalled tier and the existing core descriptor shape checks. `registry/0111_document_descriptors` validates the Document provider using the existing Sandboxed descriptor and lifecycle shape checks. PostgreSQL validation function bodies have no typed Reinhardt operation. `identity/0133_disabled_preinstalled_tools` adds a nullable list to the existing Tenant execution settings table. Seed writes do not update the setting.

`registry/0112_builtin_skill_removals` keeps the Agent contract's tool-only `remove_default` check away from the built-in Skill IDs `AgentBindings` accepts (#1355): the wrapper removes `aidash.*` entries before delegating to the previous validator, which stays the authority for Tool names. PostgreSQL validation function bodies have no typed Reinhardt operation. Rollback restores the previous validator, so new registrations that remove built-in Skills are refused until the migration is reapplied.

`knowledge/0073_merge_topology_and_memory_learning` joins the Topology's
`knowledge/0069_memory_request_scope` with Built-in Memory's learning history
(`0070_memory_learning_enrollments` to `0072_memory_deletion_replay_fences`,
#1205). `registry/0117_merge_topology_and_memory_queries` joins the Topology's
descriptor and Agent contract history (`0105_conductor_tools` to
`0116_team_stop_tool`) with `registry/0108_memory_query_descriptors`.
Both are empty: the two sides change different columns and each descriptor
wrapper delegates every operation it does not own to the validator it
replaced, so either order of application gives the same contract. The merge
keeps both histories' names, so a database that already applied either side
records nothing twice.

Issue #1933 adds `execution/0303_provider_usage`. Historical estimates remain
on Usage Records. New records leave these fields null and the obsolete
calibration sample table is removed. `registry/0129_keyless_output` permits
Keyless models to omit the provider output maximum. `execution/0322_merge_provider_usage`
and `registry/0131_merge_registry_tools_and_keyless_output` join those heads
with `develop/0.1.0` without schema or data changes.

`execution/0306_upload_transfer_leases` adds nullable fields to the physical
reservation ledger from 0118. A transfer keeps its own UUID and deadline.
The tus ID identifies the protected upload and survives termination until
cleanup, so there is no cascading foreign key. Assemblies check the net
charge when replacing their parts. Stop older writers and collectors before
activation. Drain leased reservations before downgrading or reversing it.

`workspaces/0145_drop_task_plan_node_stops` drops the `task_plan_node_stops` table (and its forced RLS policy in SQL forward/backward scripts), because remote Node stop tracking and 30-second reconciliation moved into the Subnode Journal (`EndKind::Node` in `ends_unconfirmed`, reconciled by `conductor/journal/reconcile.rs`) (#1732).

`identity/0182_run_inputs` (after `identity/0181_merge_topology_and_model_relations`
and `execution/0191_authorization_read_model_state`) creates
`authorization_run_inputs` and `authorization_publications` (ADR 0221). SQL
assets add the `walk` and `audience_scope` checks and the forced Tenant row
policies, which Reinhardt has no typed operations for. `identity/0183_run_inputs_keys`
is database-only and adds the Tenant references and the lookup indexes that
the models do not declare. Rows written before these migrations get no Run
Inputs (ADR 0221, decision 8); recreate rig databases.

`identity/0184_merge_decisions_and_inputs` joins the decision count guards
and Run Input keys. `execution/0309_merge_placement_and_cache` joins the
placement wait fence and cache retention. Both are empty migrations. Keep
the existing names on both sides so an upgrade from either branch can apply
the missing dependencies once. Schedule a write pause for cache retention
index creation on the usage ledger before restarting workers.

`execution/0310_ask_delivery` adds nullable delivery metadata to Run Inputs.
Apply it before deploying the readers in ADR 0239. Roll back writers and
readers before reversing the column addition. Reversal loses delivery proof.

`identity/0185_cache_placement` gives the server and worker the same
Tenant-scoped placement digest for ADR 0116 cache keys. PostgreSQL function
privileges and SECURITY DEFINER are outside Reinhardt's typed schema operations.
Apply before starting the new binary. Old cache entries expire under their
old keys. Roll the binaries back before dropping the function.

`execution/0323_task_settlements` (after `execution/0322_merge_provider_usage`)
creates `execution_task_settlements` and
`execution_external_effect_acknowledgements` (ADR 0253, #2075). Both are keyed
by Tenant first, because one database can hold the Home and the executing side
of a Run in different Tenants. Checks tie each subject to its identifiers and
its dispositions. It also adds the nullable `space_ancestor_seq` to
`execution_task_layers`, which records the Folds that the Space Base of a layer
rests on. `workspaces/0154_task_abandoned_by_run` records which Run and
which attempt gave a child Task up. `workspaces/0155_deliverable_lineage_taint`
(after both) creates `workspace_deliverable_lineage_events`, adds the nullable
`deliverable_id` to `channel_attachments`, which names the Deliverable an
attachment is a copy of, and lets a Task name the deliverable of a closed Root
that it corrects. The raw SQL of 0323 and 0155
covers only what Reinhardt has no typed operation for: forced row-level
security, Tenant policies, identity and expression indexes, partial and
descending indexes, and `CURRENT_TIMESTAMP` defaults. There is no backfill: a
Task that failed before 0323 has no settlement and cannot be resumed (ADR 0253
Section 1). This is an intentional breaking change before the first deployment.
Reversal drops the recorded settlements. Reversing 0155 is refused with
SQLSTATE `55000` while a Task corrects a closed Root or a confirmed Deliverable
Taint exists, because the older schema has no place for either. That guard is a
read-only block that runs before any DDL, which Reinhardt cannot express.

`identity/0186_remote_execution_resume` (after `identity/0185_cache_placement`)
adds the nullable `resume` column to `authorization_remote_execution` (ADR 0253
Section 5). The Home keeps the last resume it sent for a grant there, so it can
send the same one again or end the Task as it was when the Node refuses.
Reversal drops it, and a resume whose answer was lost can no longer be repeated.

`registry/0132_accepted_inputs_query_policy` replaces
`public.aidash_source_declaration_is_valid(jsonb,text)` so a Context Source
declaration must name the `accepted-inputs-first@1` Query Policy (ADR 0249,
#2135). The upgrade refuses (SQLSTATE `55000`) while a stored definition or a Run
Binding snapshot uses the retired `task-inputs@1`, either by name or because its
declaration omits `query`, which meant the same. A published package never
blocks it: its row is immutable history, and installation refuses one that names
the retired policy and pins the current one where a package names none.
Snapshots of the built-in Memory are
exempt, because Rust still recognizes the bytes of the release that admitted
those Runs. No stored bytes are rewritten. A definition without a
`context_source` declares no policy and does not block the upgrade; its adapter
uses the query order of the running release.
Reverse migration restores the 0045 body.

`execution/0324_external_agent_profile_holds` (database-only, after
`0323_task_settlements`) creates `external_agent_profiles`,
`external_agent_profile_waits`, and `external_agent_aimd_signals` with Tenant
foreign keys, check constraints, lookup indexes, and forced Tenant RLS policies
in SQL assets (ADR 0252). `external_agent_profiles.due_at` says when a hold must be
looked at again and has a partial index, so the sweep reads only due accounts;
`external_agent_aimd_signals.retry_after_until` says until when a throttled harness
asked to wait. `execution/0325_external_agent_profile_holds_state`
records the matching ORM state.

`execution/0326_settle_wait_state` (after `0325_external_agent_profile_holds_state`)
gives `settle_requests` a `request_id` and moves every Run whose request is in
flight to the Settle Wait state that names it (ADR 0227 Section 1). It also
replaces `aidash_stint_transition()`, so that entering Settle Wait does not end
the Stint. Apply it before starting the new binary. Reversal puts each waiting
Run back in the phase it resumes.

`execution/0327_conductor_request_ledgers` (after `0326_settle_wait_state`)
creates `conductor_request_ledgers`,
one row per Card holding its Conductor Request ledger (ADR 0240). The Card
Writer writes it only while it holds the Card's `card_heads` row. SQL assets
add the tenant-scoped foreign key to `threads`, the forced Tenant row policy
and the partial index the 30-second Card sweep reads, which Reinhardt has no
typed operations for. Nothing is backfilled: a Card gets its row when its
Conductor (0.1.17 or later) runs with `[deployment] conductor_requests_enabled`.
Roll back the writers before reversing it; reversal drops every open request.

`execution/0328_blob_deletion_fencing` (after `execution/0327_conductor_request_ledgers`)
prepares blob I/O outside transactions (ADR 0255, #2101, #1903). Every
`core_blob_uploads` reservation now names its `purpose`: existing rows are
backfilled to `object`, or `tus` when they carry a transfer ID. Staging
reservations (`snapshot`, `checkpoint_tree`, `fold`, `stint_rebase`,
`space_base`) must also name an `owner_id`, a digest, a lease and a positive
`storage_generation`; object and tus reservations get theirs together with
their digest. `core_blobs.storage_generation` names the generation-scoped key a
catalogued blob lives under. It has no default and is `NOT NULL`: a store
written by an earlier build is not supported, so the migration refuses a
database that catalogues any blob. Create such a database again.
`core_blob_deletions` holds one deleting marker per Tenant digest while a
collector deletes one generation's object outside any transaction; it has the
same forced Tenant row policy as the other blob tables. The server draws
storage and deletion generations at random, so that Cells with their own
databases never pick the same key on shared object storage; the database holds
no allocator. Typed operations create the columns, checks, indexes and table.
`purpose` has no default and an older binary neither writes it nor honours
markers and generation keys, so this migration needs the standard upgrade
order: scale the server and every worker to zero, let them drain, migrate, then
start the new version. Raw SQL is used only for the row policy
and the purpose backfill, which Reinhardt cannot express, and for the
reverse-only preconditions. Before reversing, stop every writer and let
collection finish: the downgrade refuses while any reservation bound to a
generation, catalogued blob or deleting marker remains, because an older binary
reads no generation keys and knows no markers. Once the new version has stored a
blob, go back by restoring the backup taken before the upgrade.

`execution/0329_checkpoint_trees` (after `execution/0328_blob_deletion_fencing`)
and its state-only companion `execution/0330_checkpoint_trees_state` add
Checkpoint Trees (ADR 0255, #2101, #1903). A saved checkpoint records
its fixed capture provenance (input base and inherited versions, Space
ancestor with its position in the lineage log, patch provenance as JSON, capture Task generation, derivation
format and archive size) and its materialization (state, counted attempts,
error, request and update times, the three published versions and the
retained and restore byte counts). CHECKs tie the states together: a ready
tree names all three versions and both byte counts, only a saved checkpoint
has an in-flight or published tree, and an error kind always comes with
its detail. Tenant-scoped foreign keys pin every input and output version.
`execution_space_base_versions.constructing_for` names the checkpoint whose
tree is still building a version; the version collector keeps such a row
only while that tree is pending. Layer commands gain `command_kind`
(`lifecycle` or `materialize_checkpoint`), a cascading `checkpoint_id` and a
claim token and expiry, so the Layer outbox never runs a materialize command
and the dedicated Materializer claims at most one per checkpoint. A
snapshot's input pin in `execution_layer_captures` also records the Space
ancestor and patch version, so a rebase while the snapshot streams cannot
collect a version its capture provenance is about to name. Capacity
waits gain the checkpoint they pinned, so a capacity deadline never bounces a
wait whose checkpoint is still being captured or materialized, and a shortage
in between does not lose the pin. Commands and waits name a checkpoint of
their own Tenant. Typed operations create every column and index and every
other constraint. Raw SQL is used only for the wait's foreign key, whose
`SET NULL (checkpoint_id)` keeps the Tenant and has no typed form, and for the
reverse-only drain checks. An older binary cannot read a materialize command and
would collect the inputs of a pending tree, so the upgrade order of 0328 applies:
drain the server and every worker, migrate, then start the new version (ADR 0255,
Compatibility gate). Before
reversing, stop the
Materializer and let it drain: the downgrade refuses while any materialize
command or version under construction remains, because an older binary
cannot parse the command and would read the version as published.

For #2016, `execution/0331_activation_wake_schedule` stores on each Run what
wakes it (`wake_kind`) and when (`next_wake_at`), so that an activation scan
finds its candidates read-only through an index (ADR 0257). Typed operations add
both columns. Raw SQL is used for the CHECK constraint, the partial and
expression indexes, the PL/pgSQL functions and triggers that keep the columns
current, and the backfill of existing Runs. A wait that the domain cannot decode
is due at once, so that it is repaired. `aidash_compute_task_execution_wake`
repeats the domain's wake rules: a change to `due()` or to a waiting state needs
a migration that replaces the function. The reverse migration restores the
earlier activation triggers.

`execution/0332_card_judge_requests` adds the queue through which a Work Queue
judgment reaches the Card Writer (ADR 0233, section 3). Its `card_id` only
routes the request and has no foreign key, because a worker that adds a request
must not lock the Card. A typed operation creates the table. Raw SQL is used for
the Tenant-scoped foreign keys, the CHECK and uniqueness constraints, the
partial indexes, the default of `created_at` and row level security. Before
reversing, stop the judges and let the Card Writer apply every waiting request:
the reverse migration drops the table with the requests it still holds.

`execution/0333_drive_job_staging` and its state-only companion
`execution/0334_drive_job_staging_state` let a Drive job upload without an open
transaction (ADR 0234, #2015). `drive_jobs.owner_token` fences the claim of one
worker, and `drive_job_staging` holds one leased row per job and digest from
before the upload until the publication. `core_blob_uploads` accepts the
purpose `drive_job`, whose `owner_id` is the job. Raw SQL is used only for the
forced Tenant row policy.

`execution/0335_journal_maintenance` (after
`execution/0334_drive_job_staging_state`, #1972) adds what the maintenance of
Context Journals has to remember: when to look at a journal again, how often
archiving failed, and whether events or an erasure are still to be cleaned up.
`core_blob_uploads` accepts the purpose `journal_archive`, and a journal counts as
an owner of the blob that its `archive_digest` names. Reversing it needs every
archive upload to have ended, because the older purpose check refuses such rows.
`identity/0201_journal_retention` (after
`identity/0199_provider_credential_claims_state`) adds the Tenant's archive mode
and retention days. Absent values read as `disabled` and 365 days. Both use typed
operations only.

`identity/0187_plan_refresh_claims` and its state-only companion
`identity/0188_plan_refresh_claims_state` add
`plan_connection_refresh_claims`, one row per Plan Connection that leases a
token refresh, a disconnect or a retirement to one worker while it talks to the
provider outside a transaction (ADR 0007, ADR 0234).
`identity/0189_oauth_client_changes` reserves an OAuth Client for one change
while its secret is written, and `identity/0190_retired_secret_resources` keeps
the name of a deleted Secret Store resource: `credential_store_resources` for the
PostgreSQL Store, and the Deployment-wide `retired_secret_names`, which outlives
a Tenant's purge, for a Store outside the database.
`identity/0191_identity_restorations` records a restoration of an External
Identity before the common authentication service is asked for it, so that one
whose administrator lost the grant meanwhile is withdrawn (ADR 0234).

`workspaces/0156_queue_limit_tombstones` (after
`workspaces/0155_deliverable_lineage_taint`) adds `cleared` to
`thread_queue_limits` (#1768). Clearing a cap keeps its row and raises its
revision, so a browser that still shows the older cap cannot write over it.
Reversal deletes the cleared rows before it drops the column, because the older
schema reads every row as a cap in force. That step is raw SQL: the table forces
row security, and Reinhardt has no typed operation that opens Deployment Scope.

`workspaces/0157_task_updated_at` (after `workspaces/0156_queue_limit_tombstones`)
records when each Task last changed for the App API (ADR 0248). A PostgreSQL
trigger sets `tasks.updated_at` to the creation time on insert and stamps later
changes, including reopens without a Task event. Existing rows stay null until
their next change. For these Tasks the App API uses the last recorded Task
event, falling back to creation when no change can be dated. This preserves
closed Threads and avoids treating the upgrade as a change to every Task.
Reversal removes the trigger, its function and the column, losing timestamps
that were only recorded on the row.

`identity/0200_time_zones` (after `identity/0191_identity_restorations`, #1867)
adds two nullable text columns: `dashboard_identities.time_zone`, a person's IANA
zone, and `tenants.default_time_zone`, a Tenant's default. Neither is backfilled.
A person's zone is recorded by their next sign-in in a browser; an absent Tenant
default reads as UTC until the Tenant's creator records a zone in it or a Tenant
Administrator sets one. Reversing it drops both columns and the zones in them.

`identity/0192_site_signin_claims` through `0199_provider_credential_claims_state`
run after `identity/0200_time_zones`, which reached the release branch first (#2015).
They add the claim tables that reserve a Saved Site Sign-in, an OAuth Connection, a
Tenant Secret or a Provider Credential for one worker while it talks to the Secret
Store or the provider outside a transaction (ADR 0234).

`identity/0202_tenant_home_local` (after `identity/0201_journal_retention`, #2285)
adds the `SECURITY DEFINER` predicate `public.aidash_tenant_home_local(text)`,
worker write guards on `tenants`, `tenant_instructions`, and
`tenant_execution_settings` so a Cell-bound `aidash_worker` never writes Tenant-wide
settings on a non-home replica or multi-Cell Tenant without exposing placement tables,
and the `cell_notice_tenant_settings` trigger so changes to the five replicated
`tenants` setting columns advance `cell_home_revisions` for replica refresh
(ADR 0198). Reversing it drops those triggers and functions.

`registry/0140_script_tools_descriptor` extends the PostgreSQL descriptor validator for `transport = "script"` (#1657); validation function bodies have no typed Reinhardt operation. `registry/0141_script_tools`, `registry/0142_script_tools_rls`, and `registry/0143_script_tools_state` add Script tool dependency, test receipt, invocation, and Agent call tables with Row-Level Security policies (`sql/{forward,backward}/0142_script_tools_rls.sql`), and record which Script command an egress credential belongs to. `execution/0340_script_tool_model_calls` records Script tool model-call attribution. `workspaces/0158_duty_script_tools` lets a Duty, a saved script version and a script run name an exact Script tool version instead of code, and `workspaces/0159_duty_script_tools_state` records those columns in the ORM state. `workspaces/0160_record_write_digest` adds `app_request_keys` with its Row-Level Security policy (`sql/{forward,backward}/0160_app_request_keys_rls.sql`), which keeps the digest of every keyed request, so that a repeat is known after retention pruned what the request wrote. Roll back only after no Duty, version or run names a Script tool: the older columns require code.

`identity/0203_decision_counts_state` and `knowledge/0091_drive_index_relations`
reconcile logical state with the registered models (#1922, #2262). Decision
counts use the decision stream's sequence and keep their physical guards from 0182. The Drive staging models declare both composite foreign keys installed by 0077. Neither checkpoint changes PostgreSQL tables on apply or rollback.

`execution/0336_cancelled_failure_delivery_backoff` (after
`execution/0335_journal_maintenance`, #2268) updates
`public.aidash_compute_task_execution_wake` so a cancelled `FailureDelivery`
wait with a recorded `last_delivery_error` classifies as `timed` at its
`wake_at` deadline (agreeing with `derive_scheduling`, `wake_schedule`,
`activation::due_read_only`, and `claim_failure_delivery`) while an initial
cancelled `FailureDelivery` (`last_delivery_error` absent/null) and ordinary
cancelled Runs stay `immediate`, and malformed cancelled rows classify as
`repair`. It backfills existing rows under Deployment Scope and reverses by
restoring the `0331` function body and recomputing affected rows.

`execution/0337_pod_heartbeats` (after `execution/0336_cancelled_failure_delivery_backoff`, #1920)
adds `execution_pod_heartbeats` with its forced row-level policy, physical-only
`execution_task_pods_heartbeat_key` FK target, and incarnation trigger so pure
heartbeat renewals stay outside held slot locks. Reversal folds timestamps back
into the current generation under Deployment Scope before dropping the physical
FK, unique key, and table.

`identity/0204_relay_runs` (after `identity/0203_decision_counts_state`, #2205)
records the contributing Runs of combined system notices on their publication.
Existing rows retain their single producer. Upgrade all readers before enabling
new writers. Reversing the migration drops this lineage.

`execution/0338_staging_claims` (after `execution/0337_pod_heartbeats`, #1939)
adds `execution_staging_claims` with a tenant-scoped Space foreign key and
forced row-level security so short, renewable claims serialize Space Base blob
transfers across replicas. Reversal drops the claims while the Runner retains
its resumable uploads.

`execution/0339_pinned_definition_locks` (after `execution/0338_staging_claims`
and `registry/0125_playbook_definition_lock`, #2298) adds a tenant-scoped
gateway function to lock and return exact Registry pins in key order. The
existing single-definition function remains available. Reversal drops only
the batch function.

`workspaces/0161_completion_review_overrides` (after
`workspaces/0160_record_write_digest`) adds nullable Completion Review
overrides to Threads and Duties. Existing records inherit the Scratch Space
default. Reversing it drops both overrides.

`execution/0341_fold_verification_and_completion_reviews` (after
`execution/0340_script_tool_model_calls` and `workspaces/0161_completion_review_overrides`)
stores verification attempts per Fold target and decisions per Card (ADR 0271).
PostgreSQL DDL enforces tenant isolation, references, and partial unique indexes
for one verification per target and one open review per Thread. Reversal drops
both tables and their history. Drain pending verifications and reviews first.

`registry/0146_app_kind_and_tools` admits the `app` Registry kind and App Configurator tools (`app_find`, `app_request`, `app_place`, `app_scaffold`, `app_validate`, `app_register`, #1658), and the `data_flows` of a Script tool (#1657 d7), using PostgreSQL validation SQL (`sql/{forward,backward}/0146_app_kind_and_tools.sql`) because validator function bodies have no typed Reinhardt operation. `registry/0147_app_kind_state` records the matching `registry_kind_model_enum_check` model enum state (`app`). `registry/0148_script_tool_flows`, `registry/0149_script_tool_flows_rls`, and `registry/0150_script_tool_flows_state` add `script_tool_flows` with its partial unique index and Row-Level Security policy (`sql/{forward,backward}/0149_script_tool_flows_rls.sql`). `execution/0342_app_previews` and `execution/0343_app_previews_state` add `placement_id` on `core_previews` for per-Placement app origins. `workspaces/0162_tenant_apps`, `workspaces/0163_tenant_apps_row_level_security`, and `workspaces/0164_tenant_apps_state` add `app_serving_versions`, `app_placements`, `app_placement_changes`, `app_pins`, and `app_recent_opens` with Row-Level Security policies (`sql/{forward,backward}/0163_tenant_apps_row_level_security.sql`). `workspaces/0165_app_trials` adds `app_trials`, one person's read-only trial of an app version that is not in service; its tenant foreign key, its key on person and version, and its Row-Level Security policy are in `sql/{forward,backward}/0165_app_trials.sql`, because they stay outside the model state. `workspaces/0166_duty_app_placement` adds nullable `app_placement_id` on `duties`. `marketplace/0014_app_packages` adds `marketplace_app_packages`, the files of published app versions by `marketplace_versions` key, so browsing the Marketplace does not read them; it is Deployment-wide like `marketplace_versions` and outside the model state.

`workspaces/0167_duty_conductor` adds `duties.conductor` and `duty_ticks.conductor` (#1659): a Duty hands its work to the Conductor instead of an Agent or a Playbook, and a tick remembers that it did, so that the result comes back as an event. `duties_conductor_check` keeps such a Duty free of an Agent and a Playbook and gives it a Goal, and `duty_events_source_check` admits `conductor_result`. `duty_events.delivered_at` keeps when an event started its Task or reached it, because results are routed before older events. `workspaces/0168_duty_conductor_state` records the columns in the ORM state. Roll back only after no Duty names the Conductor and no `conductor_result` event is stored: the older constraints refuse both.

`workspaces/0169_duty_seats` adds `duty_seats` (#1659, ADR 0266): one row for each Duty a Topology document holds, naming the team's Thread and Task, the Duty, whether it is a standing one, and the event the Conductor waits for. `duty_plan_waits.after_seq` is the last event recorded before a document wrote its wait, so that only a later one answers it, and `duty_plan_waits.caught_up_at` with `duty_events.observed_at` lets the scheduler replay events that were delivered while the wait was being written. `workspaces/0170_duty_seats_rules` adds what the framework cannot express: the Tenant foreign key, the partial indexes, the row-level security policy, `thread_ended` in `duties_halt_check` and `thread_result` in `duty_events_source_check`. Rolling it back fails while a Duty or an event still holds one of the new values.

`execution/0344_explicit_run_control_provenance` (after
`execution/0343_app_previews_state`, #1934) rejects decreasing control revisions and
control changes that omit the revision increment. Upgrade all Run writers to
supply the source and increment the revision before applying this migration.
Rollback restores the implicit revision increment and system attribution of 0076. It leaves recorded control decisions unchanged.

`execution/0345`, `federation/0035`, `identity/0205`, `knowledge/0092`,
`workspaces/0171` and, in the Enterprise build, `billing/0009` (all named
`declared_model_state`, #2262) bring the ORM state in line with the registered
models. They are state-only: PostgreSQL keeps every index, foreign key and check
that the models leave undeclared, and gets no new check for the typed state
columns.

`execution/0346` records the foreign key `card_effects_threads_fkey` of 0316 in
the ORM state. It is state-only and changes nothing in PostgreSQL.

`identity/0206_node_name_row_lock` (after `identity/0205_declared_model_state`)
adds `public.aidash_lock_node_name(text, text)` so `aidash_worker` can acquire
the `FOR KEY SHARE` lock on `node_names` during Node purge without table-level
`UPDATE` privileges on Directory-owned `node_names`. Reversal drops only the
function.

`execution/0349_first_pod_refusals` (after `execution/0348_drive_reads_by_run`,
#2824) adds the nullable `execution_task_layer_commands.refusal`. An `EnsurePod`
command keeps the Runner refusal there that only a person can end, so that a
worker waiting for the first volume claim can read it. Rolling it back drops the
column and the refusals it holds.
