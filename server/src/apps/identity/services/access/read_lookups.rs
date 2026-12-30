//! What a walk over recorded reads has loaded, so it asks each table once per Run
//! and not once per read (ADR 0116). Loaded rows end with the walk. What passed
//! lasts while later walks ask under the same authority, until a walk fails or the
//! authority is refreshed, as `read_verdicts` does. A scope that reads under
//! another authority than the walk's, as a Remote Grant's producer does, lends
//! its own passes for as long as it does.
use super::{Access, drive::NodeChecks};
use crate::apps::drives::repository::{DriveSource, load_sources};
use crate::apps::workspaces::models::{Conversation, Message, Task};
use crate::database::lock_order::{LockKey, LockMode, LockResource};
use crate::{Result, domain};
use aidash_application::ports::authorization::visibility::provenance::RecordedRead;
use aidash_domain::registry::bindings::BindingSnapshot;
use aidash_domain::{nodes::NodeName, registry::EntityRef};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, BinOper, Expr, ExprTrait as _, IntoIden, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SelectStatement, SimpleExpr, types::PgBinOper,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use uuid::Uuid;

type Recorded = (Uuid, Uuid);
type Output = (Uuid, String, Uuid);
type EntryKey = (String, String);
type NodeEntries<T> = (String, BTreeMap<EntryKey, T>);

/// `None` from `get` means nobody asked for this key: the caller reads it itself.
#[derive(Clone)]
struct Loaded<K, V> {
	asked: BTreeSet<K>,
	found: BTreeMap<K, V>,
}

impl<K, V> Default for Loaded<K, V> {
	fn default() -> Self {
		Self {
			asked: BTreeSet::new(),
			found: BTreeMap::new(),
		}
	}
}

impl<K: Ord + Clone, V: Clone> Loaded<K, V> {
	/// Add what `other` asked and found; an earlier answer is replaced by a later one.
	fn merge(&mut self, other: &Self) {
		self.asked.extend(other.asked.iter().cloned());
		for (key, value) in &other.found {
			self.found.insert(key.clone(), value.clone());
		}
	}
	fn get(&self, key: &K) -> Option<Option<V>> {
		self.asked
			.contains(key)
			.then(|| self.found.get(key).cloned())
	}
}

impl<V: Clone> Loaded<Recorded, V> {
	fn reuse(&mut self, key: Recorded, records: &BTreeMap<Recorded, V>) {
		if !self.asked.contains(&key)
			&& let Some(row) = records.get(&key)
		{
			self.asked.insert(key);
			self.found.insert(key, row.clone());
		}
	}
}

/// Raw records only. Discarded at both ends of a walk, including failed walks.
/// Discard both the raw records and authority-keyed Node checks at walk boundaries.
/// A delivery belongs to the Run being checked, which changes during traversal.
#[derive(Default)]
struct WalkSources {
	tenant: String,
	epoch: u64,
	runs: Loaded<Recorded, domain::RunMetadata>,
	drive_files: Loaded<Uuid, DriveSource>,
	drive_checks: BTreeMap<String, std::sync::Arc<NodeChecks>>,
}

/// Raw inputs shared by the member projections of one Task Plan only.
/// Do not store lists of dependencies, outputs, grants or decisions here.
/// Each projection must still check every dependency of the output it shows.
pub(crate) struct PlanSources {
	// Reachability only. Each publisher still checks discovery and every grant.
	silent: BTreeSet<String>,
	tenant: String,
	deployment: String,
	node: Option<NodeName>,
	subject: String,
	subjects: Vec<String>,
	credential: Uuid,
	epoch: u64,
	runs: BTreeMap<Recorded, domain::RunMetadata>,
	tasks: BTreeMap<Recorded, domain::Task>,
	messages: BTreeMap<Recorded, domain::Message>,
	pub(crate) bindings: BTreeMap<Uuid, Arc<BindingSnapshot>>,
	pub(crate) files: BTreeMap<Uuid, DriveSource>,
}

#[derive(Default)]
pub(crate) struct ReadLookups {
	pub(crate) plan: Option<Box<PlanSources>>,
	sources: WalkSources,
	tasks: Loaded<Recorded, domain::Task>,
	messages: Loaded<Recorded, domain::Message>,
	conversations: Loaded<Recorded, domain::Conversation>,
	attachments: Loaded<Recorded, Uuid>,
	producers: Loaded<Output, Vec<Uuid>>,
	grants: Loaded<Output, Vec<Uuid>>,
	walking: bool,
	/// Set by the Thread detail read: its row pages load their raw rows in one
	/// statement per table, as `/api/state` does (#1294).
	pub(crate) preload_rows: bool,
	state: Option<StateRows>,
	passes: Passes,
	/// Evaluations already allowed under this authority (`Access::repeat_key`).
	pub(super) allowed: BTreeSet<String>,
	/// Runs already confirmed to have no `memory_run_bindings` row in this transaction.
	absent_bindings: BTreeSet<Uuid>,
}

/// Raw rows loaded only for the dashboard read. Every row is still checked by
/// the ordinary disclosure code; this is not a cache of authorization verdicts.
struct StateRows {
	authority: String,
	epoch: u64,
	tasks: BTreeMap<Recorded, domain::Task>,
	source_tasks: Loaded<Recorded, domain::Task>,
	source_messages: Loaded<Recorded, domain::Message>,
	source_conversations: Loaded<Recorded, domain::Conversation>,
	source_attachments: Loaded<Recorded, Uuid>,
	outputs: Loaded<Output, Vec<Uuid>>,
	remote_outputs: Loaded<Output, Vec<Uuid>>,
	runs: BTreeMap<Recorded, domain::RunMetadata>,
	sources: BTreeMap<Uuid, Vec<RecordedRead>>,
	/// Each page Run's Run Inputs and outputs, so a walk of the page asks once.
	ledgers: BTreeMap<Uuid, aidash_domain::provenance::Ledger>,
	/// Recorded producers of every source a page Run read.
	publication_producers: BTreeMap<(String, Uuid), Vec<Uuid>>,
	registry_reads: BTreeMap<Uuid, Vec<StateRegistryRead>>,
	definitions: Loaded<(String, String), Value>,
	catalog_restrictions: Option<NodeEntries<Option<Value>>>,
	catalog_documents: Option<NodeEntries<Value>>,
	installations: Loaded<String, Value>,
	revisions: Loaded<String, Value>,
	remote_reads: BTreeMap<Uuid, Vec<StateRemoteRead>>,
	snapshots: BTreeMap<Uuid, Option<Value>>,
	received: BTreeMap<Uuid, Option<(String, Uuid, String)>>,
	binding_runs: BTreeSet<Uuid>,
	memory_reads: BTreeSet<Uuid>,
	app_reads: BTreeSet<Uuid>,
	semantic_reads: BTreeMap<Uuid, Vec<(Uuid, i64)>>,
	core_execution_scopes: BTreeMap<
		Uuid,
		Option<Option<crate::apps::execution::capabilities::serializers::contracts::Area>>,
	>,
	humans: BTreeMap<Recorded, Vec<domain::HumanRequest>>,
}

impl StateRows {
	fn metadata(&self, run: Uuid) -> Option<&domain::RunMetadata> {
		self.runs
			.range((run, Uuid::nil())..=(run, Uuid::from_u128(u128::MAX)))
			.next()
			.map(|(_, row)| row)
	}
}

/// A walk reaches the same Run and definition many ways, so it asks about each
/// once. A walk passes only if everything it reached passes, and a failed walk
/// forgets all of this, so a list that hides one item cannot pass it by accident.
/// All of it is true of one authority: a Run visited under one chain has not been
/// visited under another.
#[derive(Default)]
pub(crate) struct Passes {
	authority: Option<String>,
	visited: BTreeSet<(Uuid, bool)>,
	dependencies: BTreeSet<(Uuid, bool)>,
	catalog_reads: BTreeSet<(Option<NodeName>, String, String, bool)>,
	restrictions: BTreeMap<(String, String, String), Option<Value>>,
	areas: BTreeMap<Uuid, bool>,
}

impl ReadLookups {
	fn forget_rows(&mut self) {
		*self = Self {
			passes: std::mem::take(&mut self.passes),
			state: self.state.take(),
			plan: self.plan.take(),
			preload_rows: self.preload_rows,
			allowed: std::mem::take(&mut self.allowed),
			..Self::default()
		};
	}
	pub(super) fn start_walk(&mut self, authority: String) {
		self.forget_rows();
		self.rebind(authority);
		self.walking = true;
	}
	/// Keep the passes only if they were made under `authority`.
	pub(crate) fn rebind(&mut self, authority: String) {
		if self.passes.authority.as_deref() != Some(authority.as_str()) {
			if self
				.state
				.as_ref()
				.is_some_and(|rows| rows.authority != authority)
			{
				self.state = None;
			}
			self.passes = Passes {
				authority: Some(authority),
				..Passes::default()
			};
		}
	}
	/// Hand the passes to a scope that reads under `authority`, which starts with
	/// none. The caller gives them back with [`ReadLookups::restore_passes`].
	pub(crate) fn lend_passes(&mut self, authority: String) -> Passes {
		std::mem::replace(
			&mut self.passes,
			Passes {
				authority: Some(authority),
				..Passes::default()
			},
		)
	}
	/// What the scope that borrowed the walk's authority leaves behind is dropped.
	pub(crate) fn restore_passes(&mut self, passes: Passes) {
		self.passes = passes;
	}
	/// A silent peer invalidates successful walks before the next list row.
	pub(super) fn forget_passes(&mut self) {
		if !self.walking {
			self.passes = Passes::default();
		}
	}
	pub(super) fn take_walk_passes(&mut self) -> Passes {
		let passes = std::mem::take(&mut self.passes);
		self.end_walk(false);
		passes
	}
	pub(super) fn end_walk(&mut self, passed: bool) {
		self.forget_rows();
		if !passed {
			self.passes = Passes::default();
		}
	}
	pub(crate) fn walking(&self) -> bool {
		self.walking
	}
	/// `native` keeps the two readers apart, as `read_verdicts` does: only one of
	/// them verifies remote dependencies.
	pub(crate) fn first_visit(&mut self, run: Uuid, native: bool) -> bool {
		!self.walking || self.passes.visited.insert((run, native))
	}
	pub(crate) fn dependency_passed(&self, run: Uuid, native: bool) -> bool {
		self.walking && self.passes.dependencies.contains(&(run, native))
	}
	pub(crate) fn remember_dependency(&mut self, run: Uuid, native: bool) {
		if self.walking {
			self.passes.dependencies.insert((run, native));
		}
	}
	pub(crate) fn catalog_read_passed(
		&self,
		node: &Option<NodeName>,
		reference: &EntityRef,
		native: bool,
	) -> bool {
		self.walking
			&& self.passes.catalog_reads.contains(&(
				node.clone(),
				reference.id.clone(),
				reference.version.clone(),
				native,
			))
	}
	pub(crate) fn remember_catalog_read(
		&mut self,
		node: &Option<NodeName>,
		reference: &EntityRef,
		native: bool,
	) {
		if self.walking {
			self.passes.catalog_reads.insert((
				node.clone(),
				reference.id.clone(),
				reference.version.clone(),
				native,
			));
		}
	}
	pub(crate) fn restriction(&self, node: &str, reference: &EntityRef) -> Option<Option<Value>> {
		if !self.walking {
			return None;
		}
		self.passes
			.restrictions
			.get(&(
				node.to_owned(),
				reference.id.clone(),
				reference.version.clone(),
			))
			.cloned()
	}
	pub(crate) fn remember_restriction(
		&mut self,
		node: &str,
		reference: &EntityRef,
		restriction: &Option<Value>,
	) {
		if self.walking {
			self.passes.restrictions.insert(
				(
					node.to_owned(),
					reference.id.clone(),
					reference.version.clone(),
				),
				restriction.clone(),
			);
		}
	}
	/// Whether a Run's Working Area was readable in this walk.
	pub(crate) fn area(&self, run: Uuid) -> Option<bool> {
		if !self.walking {
			return None;
		}
		self.passes.areas.get(&run).cloned()
	}
	pub(crate) fn remember_area(&mut self, run: Uuid, readable: bool) {
		if self.walking {
			self.passes.areas.insert(run, readable);
		}
	}
	pub(crate) fn task(&self, id: Uuid, thread: Uuid) -> Option<Option<domain::Task>> {
		self.tasks.get(&(id, thread))
	}
	pub(crate) fn message(&self, id: Uuid, thread: Uuid) -> Option<Option<domain::Message>> {
		self.messages.get(&(id, thread))
	}
	pub(crate) fn conversation(
		&self,
		id: Uuid,
		thread: Uuid,
	) -> Option<Option<domain::Conversation>> {
		self.conversations.get(&(id, thread))
	}
	pub(crate) fn attachment(&self, id: Uuid, thread: Uuid) -> Option<Option<Uuid>> {
		self.attachments.get(&(id, thread))
	}
	pub(crate) fn producers(&self, thread: Uuid, kind: &str, id: Uuid) -> Option<Vec<Uuid>> {
		self.producers
			.get(&(thread, kind.to_owned(), id))
			.map(Option::unwrap_or_default)
	}
	pub(crate) fn remote_grants(&self, thread: Uuid, kind: &str, id: Uuid) -> Option<Vec<Uuid>> {
		self.grants
			.get(&(thread, kind.to_owned(), id))
			.map(Option::unwrap_or_default)
	}
}

#[derive(Deserialize)]
struct StateSource {
	run_id: Uuid,
	thread_id: Uuid,
	resource_kind: String,
	resource_id: Uuid,
}
#[derive(Deserialize)]
struct StateDriveSource {
	run_id: Uuid,
	thread_id: Uuid,
	entry_id: Uuid,
}
#[derive(Deserialize)]
struct StateRegistryRead {
	run_id: Uuid,
	entry_id: String,
	entry_version: String,
	run_only: bool,
}
#[derive(Deserialize)]
struct StateRemoteRead {
	run_id: Uuid,
	node_id: String,
	entry_id: String,
	entry_version: String,
	digest: String,
	metadata: Value,
	same_tenant: bool,
	run_only: bool,
}
#[derive(Deserialize)]
struct StateThread {
	id: Uuid,
	node: String,
}
#[derive(Deserialize)]
struct StateOwner {
	conducted: bool,
	thread_id: Uuid,
	owner_subject: String,
	/// The Duty whose own Thread this is, selected in the same statement.
	duty_id: Option<Uuid>,
}
#[derive(Deserialize)]
struct StateDocument {
	key: String,
	document: Value,
}
#[derive(Deserialize)]
struct StateRestriction {
	entry_id: String,
	entry_version: String,
	restriction: Option<Value>,
}
#[derive(Deserialize)]
struct StateDefinition {
	id: String,
	version: String,
	metadata: Value,
}
#[derive(Deserialize)]
struct StateSemanticRead {
	run_id: Uuid,
	entry_id: Uuid,
	revision: i64,
}
#[derive(Deserialize)]
struct StateRunId {
	run_id: Uuid,
}
#[derive(Deserialize)]
struct StateReceived {
	id: Uuid,
	source_node: String,
	grant_id: Uuid,
	node: String,
}
#[derive(Deserialize)]
struct StateCoreRun {
	run_id: Uuid,
	area_id: Option<Uuid>,
}
#[derive(Deserialize)]
struct StateSnapshot {
	id: Uuid,
	context: Value,
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "row", rename_all = "snake_case")]
enum StateBatchRow {
	Task(domain::Task),
	RunOutput(StateRunOutput),
	GrantOutput(StateGrantOutput),
	Definition(StateDefinition),
	Human(domain::HumanRequest),
	Source(StateSource),
	RunInput(StateRunInput),
	OwnOutput(StateRunOutput),
	Publication(StatePublication),
	DriveSource(StateDriveSource),
	Registry(StateRegistryRead),
	Remote(StateRemoteRead),
	Snapshot(StateSnapshot),
	Received(StateReceived),
	Core(StateCoreRun),
	Memory(StateRunId),
	App(StateRunId),
	Binding(StateRunId),
	Semantic(StateSemanticRead),
}

#[derive(Deserialize)]
struct StateRunOutput {
	thread_id: Uuid,
	resource_kind: String,
	resource_id: Uuid,
	run_id: Uuid,
}

#[derive(Deserialize)]
struct StateRunInput {
	run_id: Uuid,
	resource_kind: String,
	resource_id: Uuid,
	walk: String,
}

#[derive(Deserialize)]
struct StatePublication {
	resource_kind: String,
	resource_id: Uuid,
	producer_run_id: Option<Uuid>,
	relay_runs: Option<Vec<Uuid>>,
}

#[derive(Deserialize)]
struct StateGrantOutput {
	thread_id: Uuid,
	resource_kind: String,
	resource_id: Uuid,
	grant_id: Uuid,
}

#[derive(Deserialize)]
struct AttachmentMessage {
	id: Uuid,
	thread_id: Uuid,
	message_id: Uuid,
}

#[derive(Deserialize)]
struct ProducedOutput {
	thread_id: Uuid,
	resource_kind: String,
	resource_id: Uuid,
	owner: Uuid,
}

#[derive(Deserialize)]
struct StateProducedOutput {
	thread_id: Uuid,
	resource_kind: String,
	resource_id: Uuid,
	owner: Uuid,
	remote: bool,
}

#[derive(Deserialize)]
struct PublicationRelays {
	thread_id: Uuid,
	resource_kind: String,
	resource_id: Uuid,
	relay_runs: Vec<Uuid>,
}

/// Which of `wanted` nobody has asked for yet, marking them as asked.
fn unasked<V>(loaded: &mut Loaded<Recorded, V>, wanted: Vec<Recorded>) -> Vec<Uuid> {
	wanted
		.into_iter()
		.filter(|key| loaded.asked.insert(*key))
		.map(|(id, _)| id)
		.collect()
}

fn snapshot_definitions(snapshot: &Value, deployment: &str, wanted: &mut BTreeSet<EntryKey>) {
	if let Some(definitions) = snapshot.get("definitions").and_then(Value::as_array) {
		for definition in definitions {
			let identity = &definition["identity"];
			if identity["registry_deployment"].as_str() == Some(deployment)
				&& let (Some(id), Some(version)) =
					(identity["id"].as_str(), identity["version"].as_str())
			{
				wanted.insert((id.to_owned(), version.to_owned()));
			}
		}
	}
}

impl Access {
	pub(crate) fn new_plan_sources(&self) -> Box<PlanSources> {
		Box::new(PlanSources {
			silent: self.unavailable_peers.clone(),
			tenant: self.identity.tenant.clone(),
			deployment: self.node_id.clone(),
			node: self.node.clone(),
			subject: self.identity.subject.clone(),
			subjects: self.subjects.clone(),
			credential: self.identity.credential_id,
			epoch: self.tx.lock_epoch(),
			runs: BTreeMap::new(),
			tasks: BTreeMap::new(),
			messages: BTreeMap::new(),
			bindings: BTreeMap::new(),
			files: BTreeMap::new(),
		})
	}

	pub(crate) fn begin_plan_projection(&mut self, sources: &mut Option<Box<PlanSources>>) {
		self.read_lookups.plan = sources.take();
		if let Some(plan) = self.plan_sources() {
			let silent = std::mem::take(&mut plan.silent);
			self.unavailable_peers.extend(silent);
		}
	}

	pub(crate) fn end_plan_projection(&mut self, sources: &mut Option<Box<PlanSources>>) {
		*sources = self.read_lookups.plan.take();
		if let Some(plan) = sources {
			plan.silent = std::mem::take(&mut self.unavailable_peers);
		}
	}

	pub(crate) fn plan_sources(&mut self) -> Option<&mut PlanSources> {
		let rows = self.read_lookups.plan.as_ref()?;
		if rows.epoch != self.tx.lock_epoch()
			|| rows.tenant != self.identity.tenant
			|| rows.deployment != self.node_id
			|| rows.node != self.node
			|| rows.subject != self.identity.subject
			|| rows.subjects != self.subjects
			|| rows.credential != self.identity.credential_id
		{
			self.read_lookups.plan = None;
		}
		self.read_lookups.plan.as_deref_mut()
	}

	pub(crate) fn has_state_preload(&mut self) -> bool {
		self.current_state_rows().is_some()
	}

	fn current_state_rows(&mut self) -> Option<&StateRows> {
		self.read_lookups.state.as_ref()?;
		let authority = self.authority_context();
		let epoch = self.tx.lock_epoch();
		if self
			.read_lookups
			.state
			.as_ref()
			.is_some_and(|rows| rows.authority != authority || rows.epoch != epoch)
		{
			self.read_lookups.state = None;
		}
		self.read_lookups.state.as_ref()
	}

	pub(crate) fn state_task(&mut self, id: Uuid, thread: Uuid) -> Option<domain::Task> {
		self.current_state_rows()?.tasks.get(&(id, thread)).cloned()
	}

	pub(crate) fn state_source_task(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Option<Option<domain::Task>> {
		self.current_state_rows()?.source_tasks.get(&(id, thread))
	}
	pub(crate) fn state_source_message(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Option<Option<domain::Message>> {
		self.current_state_rows()?
			.source_messages
			.get(&(id, thread))
	}
	pub(crate) fn state_source_conversation(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Option<Option<domain::Conversation>> {
		self.current_state_rows()?
			.source_conversations
			.get(&(id, thread))
	}
	pub(crate) fn state_source_attachment(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Option<Option<Uuid>> {
		self.current_state_rows()?
			.source_attachments
			.get(&(id, thread))
	}
	pub(crate) fn state_producers(
		&mut self,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Option<Vec<Uuid>> {
		self.current_state_rows()?
			.outputs
			.get(&(thread, kind.to_owned(), id))
			.map(Option::unwrap_or_default)
	}
	pub(crate) fn state_remote_outputs(
		&mut self,
		thread: Uuid,
		kind: &str,
		id: Uuid,
	) -> Option<Vec<Uuid>> {
		self.current_state_rows()?
			.remote_outputs
			.get(&(thread, kind.to_owned(), id))
			.map(Option::unwrap_or_default)
	}
	pub(crate) async fn prepare_state_tasks(&mut self, tasks: &[domain::Task]) -> Result<()> {
		self.prepare_state_threads(&tasks.iter().map(|task| task.thread_id).collect::<Vec<_>>())
			.await?;
		if self.current_state_rows().is_none() {
			return Ok(());
		}
		let reads: Vec<_> = tasks
			.iter()
			.map(|task| (task.thread_id, "task".to_owned(), task.id))
			.collect();
		self.prepare_read_sources(&reads).await?;
		let outputs = self.read_lookups.producers.clone();
		let remote_outputs = self.read_lookups.grants.clone();
		if let Some(rows) = self.read_lookups.state.as_mut() {
			for task in tasks {
				rows.tasks.insert((task.id, task.thread_id), task.clone());
			}
			rows.outputs.merge(&outputs);
			rows.remote_outputs.merge(&remote_outputs);
		}
		Ok(())
	}

	/// Start the raw-row preload if none is active; an active one is kept.
	pub(crate) async fn ensure_state_preload(&mut self) -> Result<()> {
		if !self.has_state_preload() {
			self.begin_state_registry_preload();
			self.prepare_state_builtin_definitions().await?;
		}
		Ok(())
	}

	/// Load who produced these Messages in one statement per table. Disclosure
	/// still runs for every Message; only the raw producer rows are shared.
	pub(crate) async fn prepare_state_messages(
		&mut self,
		messages: &[domain::Message],
	) -> Result<()> {
		if messages.is_empty() {
			return Ok(());
		}
		self.ensure_state_preload().await?;
		let outputs = messages
			.iter()
			.map(|message| (message.thread_id, "message".to_owned(), message.id))
			.collect();
		self.prepare_outputs(outputs).await?;
		let producers = self.read_lookups.producers.clone();
		let grants = self.read_lookups.grants.clone();
		if let Some(rows) = self.read_lookups.state.as_mut() {
			rows.outputs.merge(&producers);
			rows.remote_outputs.merge(&grants);
		}
		Ok(())
	}
	pub(crate) fn state_run(&mut self, id: Uuid, thread: Uuid) -> Option<domain::RunMetadata> {
		self.current_state_rows()?.runs.get(&(id, thread)).cloned()
	}

	pub(crate) fn state_humans(
		&mut self,
		thread: Uuid,
		run: Uuid,
	) -> Option<Vec<domain::HumanRequest>> {
		self.current_state_rows()?
			.humans
			.get(&(run, thread))
			.cloned()
	}

	pub(crate) fn state_sources(&mut self, run: Uuid) -> Option<Vec<RecordedRead>> {
		self.current_state_rows()?.sources.get(&run).cloned()
	}

	/// The page Run's ledger, loaded with the page. `None` for a Run outside it.
	pub(crate) fn state_ledger(&mut self, run: Uuid) -> Option<aidash_domain::provenance::Ledger> {
		self.current_state_rows()?.ledgers.get(&run).cloned()
	}

	/// The recorded producers of a page Run's sources. `None` for a Run outside
	/// the page, whose sources were not loaded.
	pub(crate) fn state_publication_producers(
		&mut self,
		run: Uuid,
		sources: &[RecordedRead],
	) -> Option<BTreeMap<(String, Uuid), Vec<Uuid>>> {
		let rows = self.current_state_rows()?;
		rows.ledgers.get(&run)?;
		Some(
			sources
				.iter()
				.filter_map(|(_, kind, id)| {
					let key = (kind.clone(), *id);
					rows.publication_producers
						.get(&key)
						.map(|runs| (key, runs.clone()))
				})
				.collect(),
		)
	}

	pub(crate) fn begin_state_registry_preload(&mut self) {
		self.read_lookups.state = Some(StateRows {
			authority: self.authority_context(),
			epoch: self.tx.lock_epoch(),
			tasks: BTreeMap::new(),
			source_tasks: Loaded::default(),
			source_messages: Loaded::default(),
			source_conversations: Loaded::default(),
			source_attachments: Loaded::default(),
			outputs: Loaded::default(),
			remote_outputs: Loaded::default(),
			runs: BTreeMap::new(),
			sources: BTreeMap::new(),
			ledgers: BTreeMap::new(),
			publication_producers: BTreeMap::new(),
			registry_reads: BTreeMap::new(),
			definitions: Loaded::default(),
			catalog_restrictions: None,
			catalog_documents: None,
			installations: Loaded::default(),
			revisions: Loaded::default(),
			remote_reads: BTreeMap::new(),
			snapshots: BTreeMap::new(),
			received: BTreeMap::new(),
			binding_runs: BTreeSet::new(),
			memory_reads: BTreeSet::new(),
			app_reads: BTreeSet::new(),
			semantic_reads: BTreeMap::new(),
			core_execution_scopes: BTreeMap::new(),
			humans: BTreeMap::new(),
		});
	}
	// Separate IN predicates can return extra pairs. Each caller filters by
	// the exact keys it requested before populating its own cache.
	async fn load_state_definitions(
		&mut self,
		wanted: &BTreeSet<EntryKey>,
	) -> Result<Vec<StateDefinition>> {
		let ids: BTreeSet<_> = wanted.iter().map(|(id, _)| id.as_str()).collect();
		let versions: BTreeSet<_> = wanted.iter().map(|(_, version)| version.as_str()).collect();
		let query = Query::select()
			.columns(["id", "version", "metadata"].map(Alias::new))
			.from(Alias::new("registry"))
			.and_where(Expr::col("tenant").eq(Expr::value(&self.identity.tenant)))
			.and_where(Expr::col("id").is_in(ids.into_iter().map(Expr::value)))
			.and_where(Expr::col("version").is_in(versions.into_iter().map(Expr::value)))
			.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
			.order_by(Alias::new("version"), reinhardt::query::Order::Asc)
			.to_owned();
		let keys = vec![crate::database::lock_order::LockKey::All];
		let behavior = crate::database::lock_order::late(
			self.tx.native_mut(),
			crate::database::lock_order::LockResource::Registry,
			&keys,
		);
		crate::database::lock_order::query_all(
			self.tx.native_mut(),
			crate::database::lock_order::LockResource::Registry,
			keys,
			crate::database::lock_order::LockMode::Share,
			behavior,
			query,
			None,
			None,
		)
		.await?
		.into_iter()
		.map(|row| {
			serde_json::from_value(
				reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
			)
			.map_err(Into::into)
		})
		.collect()
	}

	pub(crate) async fn prepare_state_builtin_definitions(&mut self) -> Result<()> {
		let wanted: BTreeSet<_> = aidash_application::registry::system::declarations(
			&crate::bootstrap::registry_validation(),
			&self.node_id,
		)?
		.into_iter()
		.map(|entry| (entry.id, entry.version))
		.collect();
		// One preload reads them once, whichever of its loads comes first.
		if self
			.current_state_rows()
			.is_some_and(|rows| wanted.is_subset(&rows.definitions.asked))
		{
			return Ok(());
		}
		let entries = self.load_state_definitions(&wanted).await?;
		if let Some(rows) = self.read_lookups.state.as_mut() {
			rows.definitions.asked.extend(wanted.iter().cloned());
			for entry in entries {
				let key = (entry.id, entry.version);
				if wanted.contains(&key) {
					rows.definitions.found.insert(key, entry.metadata);
				}
			}
		}
		Ok(())
	}
	pub(crate) fn state_installation(
		&mut self,
		id: &str,
	) -> Option<Result<Option<aidash_domain::marketplace::Installation>>> {
		let value = self
			.current_state_rows()?
			.installations
			.get(&id.to_owned())?;
		Some(
			value
				.map(serde_json::from_value)
				.transpose()
				.map_err(Into::into),
		)
	}
	pub(crate) fn state_revision(
		&mut self,
		id: &str,
		revision: i64,
	) -> Option<Result<aidash_domain::marketplace::Revision>> {
		let key = aidash_domain::marketplace::definitions::key(&(id, revision));
		let value = self.current_state_rows()?.revisions.get(&key)?;
		Some(match value {
			Some(value) => serde_json::from_value(value).map_err(Into::into),
			None => Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			)),
		})
	}
	pub(crate) async fn prepare_state_marketplace(&mut self, entries: &[Value]) -> Result<()> {
		if self.current_state_rows().is_none() {
			return Ok(());
		}
		let projections: Vec<_> = entries
			.iter()
			.filter_map(|value| {
				serde_json::from_value::<crate::registry::Entry>(value.clone()).ok()
			})
			.filter_map(|entry| entry.installation)
			.collect();
		let installations: BTreeSet<_> =
			projections.iter().map(|p| p.installation.clone()).collect();
		let revisions: BTreeSet<_> = projections
			.iter()
			.map(|p| aidash_domain::marketplace::definitions::key(&(&p.installation, p.revision)))
			.collect();
		let mut loaded_installations = Loaded {
			asked: installations.clone(),
			..Loaded::default()
		};
		let mut loaded_revisions = Loaded {
			asked: revisions.clone(),
			..Loaded::default()
		};
		for (table, wanted, loaded, lock) in [
			(
				"marketplace_installations",
				&installations,
				&mut loaded_installations,
				true,
			),
			(
				"marketplace_revisions",
				&revisions,
				&mut loaded_revisions,
				false,
			),
		] {
			if wanted.is_empty() {
				continue;
			}
			let mut query = Query::select();
			query
				.columns(["key", "document"].map(Alias::new))
				.from(Alias::new(table))
				.and_where(
					Expr::col("key").is_in(wanted.iter().map(|key| Expr::value(key.as_str()))),
				);
			let rows: Vec<StateDocument> = if lock {
				query.order_by(Alias::new("key"), reinhardt::query::Order::Asc);
				let keys = vec![crate::database::lock_order::LockKey::All];
				let behavior = crate::database::lock_order::late(
					self.tx.native_mut(),
					crate::database::lock_order::LockResource::MarketplaceInstallations,
					&keys,
				);
				crate::database::lock_order::query_all(
					self.tx.native_mut(),
					crate::database::lock_order::LockResource::MarketplaceInstallations,
					keys,
					crate::database::lock_order::LockMode::Share,
					behavior,
					query,
					None,
					None,
				)
				.await?
				.into_iter()
				.map(|row| {
					serde_json::from_value(
						reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
					)
					.map_err(Into::into)
				})
				.collect::<Result<Vec<_>>>()?
			} else {
				let (sql, values) = query.build(PostgresQueryBuilder);
				self.fetch_rows(&sql, values).await?
			};
			for row in rows {
				loaded.found.insert(row.key, row.document);
			}
		}
		if let Some(rows) = self.read_lookups.state.as_mut() {
			rows.installations = loaded_installations;
			rows.revisions = loaded_revisions;
		}
		Ok(())
	}
	pub(crate) fn state_catalog_document(
		&mut self,
		node: &str,
		reference: &EntityRef,
	) -> Option<Option<Value>> {
		if self.inherited_lease {
			return None;
		}
		let (loaded_node, documents) = self.current_state_rows()?.catalog_documents.as_ref()?;
		(loaded_node == node).then(|| {
			documents
				.get(&(reference.id.clone(), reference.version.clone()))
				.cloned()
		})
	}
	pub(crate) async fn remember_state_documents(&mut self, documents: &[Value]) -> Result<()> {
		if self.current_state_rows().is_none() {
			return Ok(());
		}
		let node = self.catalog_node().await?;
		let documents = documents
			.iter()
			.filter_map(|document| {
				Some((
					(
						document.get("id")?.as_str()?.to_owned(),
						document.get("version")?.as_str()?.to_owned(),
					),
					document.clone(),
				))
			})
			.collect();
		if let Some(rows) = self.read_lookups.state.as_mut() {
			rows.catalog_documents = Some((node.to_string(), documents));
		}
		Ok(())
	}
	pub(crate) fn state_restriction(
		&mut self,
		node: &str,
		reference: &EntityRef,
	) -> Option<Option<Value>> {
		let (loaded_node, rows) = self.current_state_rows()?.catalog_restrictions.as_ref()?;
		(loaded_node == node).then(|| {
			rows.get(&(reference.id.clone(), reference.version.clone()))
				.cloned()
				.flatten()
		})
	}
	pub(crate) async fn prepare_state_restrictions(&mut self) -> Result<()> {
		if self.current_state_rows().is_none() {
			return Ok(());
		}
		let node = self.catalog_node().await?;
		let (sql, values) = Query::select()
			.columns(["entry_id", "entry_version", "restriction"].map(Alias::new))
			.from(Alias::new("authorization_catalog"))
			.and_where(Expr::col("tenant").eq(Expr::value(&self.identity.tenant)))
			.and_where(Expr::col("node").eq(Expr::value(node.as_str())))
			.and_where(Expr::col("enabled"))
			.build(PostgresQueryBuilder);
		let loaded: Vec<StateRestriction> = self.fetch_rows(&sql, values).await?;
		let rows = loaded
			.into_iter()
			.map(|row| ((row.entry_id, row.entry_version), row.restriction))
			.collect();
		if let Some(state) = self.read_lookups.state.as_mut() {
			state.catalog_restrictions = Some((node.to_string(), rows));
		}
		Ok(())
	}
	pub(crate) fn exclude_preloaded_definitions(&mut self, keys: &mut BTreeSet<EntryKey>) {
		if let Some(rows) = self.current_state_rows() {
			keys.retain(|key| !rows.definitions.asked.contains(key));
		}
	}

	pub(crate) fn state_definition(
		&mut self,
		reference: &EntityRef,
	) -> Option<Result<crate::registry::Entry>> {
		let value = self
			.current_state_rows()?
			.definitions
			.get(&(reference.id.clone(), reference.version.clone()))?;
		Some(match value {
			Some(value) => serde_json::from_value(value).map_err(Into::into),
			None => Err(crate::Error::NotFound(format!(
				"entity {}@{}",
				reference.id, reference.version
			))),
		})
	}
	pub(crate) fn state_registry_reads(&mut self, run: Uuid) -> Option<Vec<(String, String)>> {
		let own = self.checks_own_discovery(run);
		Some(
			self.current_state_rows()?
				.registry_reads
				.get(&run)?
				.iter()
				.filter(|read| own || !read.run_only)
				.map(|read| (read.entry_id.clone(), read.entry_version.clone()))
				.collect(),
		)
	}
	pub(crate) fn state_remote_reads(
		&mut self,
		run: Uuid,
	) -> Option<Vec<aidash_application::ports::federation::registry_reads::RegistryJournalRow>> {
		let own = self.checks_own_discovery(run);
		Some(
			self.current_state_rows()?
				.remote_reads
				.get(&run)?
				.iter()
				.filter(|read| own || !read.run_only)
				.map(|read| {
					(
						read.node_id.clone(),
						read.entry_id.clone(),
						read.entry_version.clone(),
						read.digest.clone(),
						read.metadata.clone(),
						read.same_tenant,
					)
				})
				.collect(),
		)
	}
	pub(crate) fn state_binding_exists(&mut self, run: Uuid) -> Option<bool> {
		let rows = self.current_state_rows()?;
		rows.metadata(run)?;
		Some(rows.binding_runs.contains(&run))
	}
	pub(crate) fn binding_absent(&self, run: Uuid) -> bool {
		self.read_lookups.absent_bindings.contains(&run)
	}
	pub(crate) fn remember_absent_binding(&mut self, run: Uuid) {
		self.read_lookups.absent_bindings.insert(run);
	}
	pub(crate) fn clear_absent_binding(&mut self, run: Uuid) {
		self.read_lookups.absent_bindings.remove(&run);
	}
	pub(crate) fn state_memory_reads(&mut self, run: Uuid) -> Option<bool> {
		let rows = self.current_state_rows()?;
		rows.metadata(run)?;
		Some(rows.memory_reads.contains(&run))
	}
	/// Whether the Run has read data through an App or a Script tool.
	pub(crate) fn state_app_reads(&mut self, run: Uuid) -> Option<bool> {
		let rows = self.current_state_rows()?;
		rows.metadata(run)?;
		Some(rows.app_reads.contains(&run))
	}
	pub(crate) fn state_semantic_reads(&mut self, run: Uuid) -> Option<Vec<(Uuid, i64)>> {
		self.current_state_rows()?.semantic_reads.get(&run).cloned()
	}
	pub(crate) fn state_received(&mut self, run: Uuid) -> Option<Option<(String, Uuid, String)>> {
		self.current_state_rows()?.received.get(&run).cloned()
	}
	pub(crate) fn state_core_area(
		&mut self,
		run: Uuid,
	) -> Option<Option<Option<crate::apps::execution::capabilities::serializers::contracts::Area>>>
	{
		self.current_state_rows()?
			.core_execution_scopes
			.get(&run)
			.cloned()
	}
	pub(crate) fn state_snapshot(&mut self, run: Uuid) -> Option<Option<Value>> {
		self.current_state_rows()?.snapshots.get(&run).cloned()
	}

	/// Load the state window's Thread rows while retaining the usual live-node and lock checks.
	pub(crate) async fn prepare_state_threads(&mut self, ids: &[Uuid]) -> Result<()> {
		self.tx.current_threads();
		// Events name their Threads in event order and more than once.
		let ids: Vec<_> = ids
			.iter()
			.copied()
			.filter(|id| {
				!self.tx.thread_nodes.contains_key(id)
					|| !self.tx.thread_owners.contains_key(&(*id, true))
			})
			.collect::<BTreeSet<_>>()
			.into_iter()
			.collect();
		if ids.is_empty() {
			return Ok(());
		}
		let keys: Vec<_> = ids
			.iter()
			.copied()
			.map(crate::database::lock_order::LockKey::Uuid)
			.collect();
		let (sql, values) = Query::select()
			.columns(["id", "node"].map(Alias::new))
			.from(Alias::new("threads"))
			.and_where(Expr::col("tenant").eq(Expr::value(&self.identity.tenant)))
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)))
			.build(PostgresQueryBuilder);
		let threads: Vec<StateThread> = self.fetch_rows(&sql, values).await?;
		// The Duty rides in the owner statement, so `/api/state` keeps its
		// statement count (#849) while its Threads carry `duty_id` (#1008).
		let query = Query::select()
			.columns(["thread_id", "owner_subject"].map(Alias::new))
			.expr_as(
				crate::apps::identity::repositories::nodes::conducted_thread(
					Expr::col((Alias::new("authorization_threads"), Alias::new("thread_id")))
						.into(),
				),
				Alias::new("conducted"),
			)
			.expr_as(
				crate::apps::workspaces::repositories::duties::own_duty(
					Expr::col((Alias::new("authorization_threads"), Alias::new("thread_id")))
						.into(),
					Expr::col((Alias::new("authorization_threads"), Alias::new("tenant"))).into(),
				),
				Alias::new("duty_id"),
			)
			.from(Alias::new("authorization_threads"))
			.and_where(
				crate::apps::identity::repositories::nodes::live_thread_condition(
					Expr::col((Alias::new("authorization_threads"), Alias::new("thread_id")))
						.into(),
					Expr::col((Alias::new("authorization_threads"), Alias::new("tenant"))).into(),
					Some(&self.identity.subject),
				),
			)
			.and_where(Expr::col("tenant").eq(Expr::value(&self.identity.tenant)))
			.and_where(Expr::col("thread_id").is_in(ids.iter().copied().map(Expr::value)))
			.order_by(Alias::new("thread_id"), reinhardt::query::Order::Asc)
			.to_owned();
		let behavior = crate::database::lock_order::late(
			self.tx.native_mut(),
			crate::database::lock_order::LockResource::AuthorizationThreads,
			&keys,
		);
		let owners: Vec<StateOwner> = crate::database::lock_order::query_all(
			self.tx.native_mut(),
			crate::database::lock_order::LockResource::AuthorizationThreads,
			keys,
			crate::database::lock_order::LockMode::Share,
			behavior,
			query,
			None,
			None,
		)
		.await?
		.into_iter()
		.map(|row| {
			serde_json::from_value(
				reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
			)
			.map_err(Into::into)
		})
		.collect::<Result<Vec<_>>>()?;
		for thread in threads {
			self.tx.thread_nodes.insert(thread.id, thread.node);
		}
		for owner in owners {
			self.tx.remember_thread_owner(
				owner.thread_id,
				true,
				&aidash_application::ports::authorization::threads::ThreadOwner {
					owner: owner.owner_subject,
					conducted: owner.conducted,
					duty_id: owner.duty_id,
				},
			);
		}
		Ok(())
	}

	/// State is the only caller; policies are evaluated by the usual readers.
	pub(crate) async fn prepare_state_runs(&mut self, runs: &[domain::RunMetadata]) -> Result<()> {
		self.prepare_state_runs_inner(runs, &[]).await
	}

	/// Preload Runs checked together under one authority, such as the Runs of a
	/// Thread's pending Human Requests: one preload for all of them, not one each.
	pub(crate) async fn prepare_state_inspections(
		&mut self,
		runs: &[domain::RunInspection],
	) -> Result<()> {
		let snapshots = runs
			.iter()
			.filter_map(|run| {
				run.context
					.as_ref()
					.and_then(|context| context.binding_snapshot.as_deref())
			})
			.map(serde_json::to_value)
			.collect::<std::result::Result<Vec<_>, _>>()?;
		let metadata: Vec<_> = runs.iter().map(|run| run.metadata.clone()).collect();
		self.prepare_state_runs_inner(&metadata, &snapshots).await
	}

	pub(super) fn state_run_query(
		&self,
		run_ids: &[Uuid],
		task_ids: &[Uuid],
		early_definitions: &BTreeSet<EntryKey>,
	) -> (SelectStatement, Vec<(LockResource, LockKey, LockMode)>) {
		// These are independent row reads under one authority. UNION ALL keeps the
		// ordinary visibility checks in Rust while avoiding a round trip per table.
		// Remote reads and admissions also belong to the local Tenant.
		// Their Node columns identify the peer.
		let tenant = self.identity.tenant.as_str();
		let selection = |table: &str, kind: &str, id_column: &str, ids: &[Uuid]| {
			let mut query = Query::select();
			query
				.expr_as(Expr::value(kind).cast_as("text"), Alias::new("kind"))
				.expr_as(
					SimpleExpr::FunctionCall(
						"to_jsonb".into_iden(),
						vec![Expr::col("item").into()],
					),
					Alias::new("row"),
				)
				.from_as(Alias::new(table), Alias::new("item"))
				.and_where(Expr::col(("item", "tenant")).eq(Expr::value(tenant)))
				.and_where(
					Expr::col((Alias::new("item"), Alias::new(id_column)))
						.is_in(ids.iter().copied().map(Expr::value)),
				);
			query
		};
		let mut query = selection("human_requests", "human", "run_id", run_ids);
		query.union_all(selection("tasks", "task", "id", task_ids));
		for (table, kind) in [
			("authorization_run_outputs", "run_output"),
			("authorization_remote_outputs", "grant_output"),
		] {
			let mut outputs = selection(table, kind, "resource_id", task_ids);
			outputs.and_where(
				Expr::col((Alias::new("item"), Alias::new("resource_kind")))
					.eq(Expr::value("task")),
			);
			query.union_all(outputs);
		}
		for (table, kind, id_column) in [
			("authorization_run_reads", "source", "run_id"),
			("drive_run_reads", "drive_source", "run_id"),
			("authorization_run_registry_reads", "registry", "run_id"),
			("authorization_run_remote_reads", "remote", "run_id"),
			("task_executions", "snapshot", "id"),
			("core_run_scopes", "core", "run_id"),
			("semantic_run_reads", "semantic", "run_id"),
			("authorization_run_inputs", "run_input", "run_id"),
			("authorization_run_outputs", "own_output", "run_id"),
		] {
			query.union_all(selection(table, kind, id_column, run_ids));
		}
		// The producers of what these Runs read, for the Read Recheck walk.
		let mut publications = Query::select();
		publications
			.expr_as(
				Expr::value("publication").cast_as("text"),
				Alias::new("kind"),
			)
			.expr_as(
				SimpleExpr::FunctionCall("to_jsonb".into_iden(), vec![Expr::col("item").into()]),
				Alias::new("row"),
			)
			.from_as(Alias::new("authorization_publications"), Alias::new("item"))
			.and_where(Expr::col(("item", "tenant")).eq(Expr::value(tenant)))
			.and_where(
				Expr::col((Alias::new("item"), Alias::new("resource_id"))).in_subquery(
					// orm-query-exception: select source IDs inside the publication branch of the UNION.
					Query::select()
						.column(Alias::new("resource_id"))
						.from(Alias::new("authorization_run_reads"))
						.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
						.and_where(
							Expr::col("run_id").is_in(run_ids.iter().copied().map(Expr::value)),
						)
						.to_owned(),
				),
			);
		query.union_all(publications);
		let mut received_query =
			selection("authorization_remote_admissions", "received", "id", run_ids);
		let semantic = SimpleExpr::Binary(
			Box::new(Expr::col((Alias::new("item"), Alias::new("description"))).into()),
			BinOper::PgOperator(PgBinOper::JsonGetByIndex),
			Box::new(Expr::value("semantic").into()),
		);
		let mode = SimpleExpr::Binary(
			Box::new(semantic),
			BinOper::PgOperator(PgBinOper::JsonGetAsText),
			Box::new(Expr::value("mode").into()),
		);
		received_query.and_where(mode.eq(Expr::value("required_home")));
		query.union_all(received_query);
		// Whether a Run has any of these; the reads themselves load only then.
		for (table, kind) in [
			("memory_document_reads", "memory"),
			("app_run_reads", "app"),
		] {
			let mut readers = Query::select();
			readers
				.distinct()
				.column(Alias::new("run_id"))
				.from(Alias::new(table))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("run_id").is_in(run_ids.iter().copied().map(Expr::value)));
			let mut present = Query::select();
			present
				.expr_as(Expr::value(kind).cast_as("text"), Alias::new("kind"))
				.expr_as(
					SimpleExpr::FunctionCall(
						"to_jsonb".into_iden(),
						vec![Expr::col("item").into()],
					),
					Alias::new("row"),
				)
				.from_subquery(readers, Alias::new("item"));
			query.union_all(present);
		}
		// Referenced locking CTEs hold the same shared row locks through the
		// enclosing transaction; order Registry (1300) before MemoryRunBindings (2720).
		let mut cte_entries = Vec::new();
		if !early_definitions.is_empty() {
			let ids: BTreeSet<_> = early_definitions
				.iter()
				.map(|(id, _)| id.as_str())
				.collect();
			let versions: BTreeSet<_> = early_definitions
				.iter()
				.map(|(_, version)| version.as_str())
				.collect();
			// orm-query-exception: the preload takes Registry locks in a referenced CTE.
			let mut locked = Query::select();
			locked
				.columns(["id", "version", "metadata"].map(Alias::new))
				.from(Alias::new("registry"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("id").is_in(ids.into_iter().map(Expr::value)))
				.and_where(Expr::col("version").is_in(versions.into_iter().map(Expr::value)))
				.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
				.order_by(Alias::new("version"), reinhardt::query::Order::Asc);
			crate::database::lock_order::queries::lock_cte(&mut locked, LockMode::Share);
			query.with_cte("state_locked_definitions", locked);
			cte_entries.push((LockResource::Registry, LockKey::All, LockMode::Share));
			let mut rows = Query::select();
			rows.expr_as(
				Expr::value("definition").cast_as("text"),
				Alias::new("kind"),
			)
			.expr_as(
				SimpleExpr::FunctionCall("to_jsonb".into_iden(), vec![Expr::col("item").into()]),
				Alias::new("row"),
			)
			.from_as(Alias::new("state_locked_definitions"), Alias::new("item"));
			query.union_all(rows);
		}
		// orm-query-exception: order and lock bindings in the same CTE batch as the Registry.
		let mut bindings_query = Query::select();
		bindings_query
			.column(Alias::new("run_id"))
			.from(Alias::new("memory_run_bindings"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("run_id").is_in(run_ids.iter().copied().map(Expr::value)))
			.order_by(Alias::new("run_id"), reinhardt::query::Order::Asc);
		crate::database::lock_order::queries::lock_cte(&mut bindings_query, LockMode::Share);
		query.with_cte("state_locked_bindings", bindings_query);
		cte_entries.push((
			LockResource::MemoryRunBindings,
			LockKey::All,
			LockMode::Share,
		));
		let mut binding_rows = Query::select();
		binding_rows
			.expr_as(Expr::value("binding").cast_as("text"), Alias::new("kind"))
			.expr_as(
				SimpleExpr::FunctionCall("to_jsonb".into_iden(), vec![Expr::col("item").into()]),
				Alias::new("row"),
			)
			.from_as(Alias::new("state_locked_bindings"), Alias::new("item"));
		query.union_all(binding_rows);
		(query, cte_entries)
	}

	async fn prepare_state_runs_inner(
		&mut self,
		runs: &[domain::RunMetadata],
		known_snapshots: &[Value],
	) -> Result<()> {
		if runs.is_empty() {
			self.begin_state_registry_preload();
			self.prepare_state_builtin_definitions().await?;
			return Ok(());
		}
		let task_ids: Vec<_> = runs.iter().map(|run| run.task_id).collect();
		let run_ids: Vec<_> = runs.iter().map(|run| run.id).collect();
		let mut early_definitions = BTreeSet::new();
		for entry in aidash_application::registry::system::declarations(
			&crate::bootstrap::registry_validation(),
			&self.node_id,
		)? {
			early_definitions.insert((entry.id, entry.version));
		}
		for snapshot in known_snapshots {
			snapshot_definitions(snapshot, &self.node_id, &mut early_definitions);
		}
		// A page that locked its Thread owners first is past the Registry's rank
		// (ADR 0256). The batch below waits for its locks, so these definitions
		// join the later load, which asks without waiting.
		let late_definitions = if crate::database::lock_order::late(
			self.tx.native_mut(),
			crate::database::lock_order::LockResource::Registry,
			&[crate::database::lock_order::LockKey::All],
		)
		.is_some()
		{
			std::mem::take(&mut early_definitions)
		} else {
			BTreeSet::new()
		};
		let (query, cte_entries) = self.state_run_query(&run_ids, &task_ids, &early_definitions);
		let (sql, values) = query.build(PostgresQueryBuilder);
		let batch: Vec<StateBatchRow> = crate::database::lock_order::queries::query_cte_all(
			self.tx.native_mut(),
			cte_entries,
			&sql,
			values,
		)
		.await?
		.into_iter()
		.map(|row| {
			serde_json::from_value(reinhardt::db::orm::QueryRow::from_backend_row(row).data)
				.map_err(Into::into)
		})
		.collect::<Result<Vec<_>>>()?;
		let (
			mut tasks,
			mut run_outputs,
			mut grant_outputs,
			mut early_rows,
			mut humans,
			mut sources,
			mut registry,
			mut remote,
			mut snapshots,
			mut received,
			mut core_runs,
			mut memory,
			mut app_readers,
			mut bindings,
			mut semantic,
		) = (
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
			Vec::new(),
		);
		let mut run_inputs: Vec<StateRunInput> = Vec::new();
		let mut own_outputs: Vec<StateRunOutput> = Vec::new();
		let mut publication_producers = BTreeMap::new();
		for row in batch {
			match row {
				StateBatchRow::Task(row) => tasks.push(row),
				StateBatchRow::RunOutput(row) => run_outputs.push(row),
				StateBatchRow::GrantOutput(row) => grant_outputs.push(row),
				StateBatchRow::Definition(row) => early_rows.push(row),
				StateBatchRow::Human(row) => humans.push(row),
				StateBatchRow::Source(row) => sources.push(row),
				StateBatchRow::RunInput(row) => run_inputs.push(row),
				StateBatchRow::OwnOutput(row) => own_outputs.push(row),
				StateBatchRow::Publication(row) => {
					let mut runs = row.relay_runs.unwrap_or_default();
					runs.extend(row.producer_run_id);
					publication_producers.insert((row.resource_kind, row.resource_id), runs);
				}
				StateBatchRow::DriveSource(row) => sources.push(StateSource {
					run_id: row.run_id,
					thread_id: row.thread_id,
					resource_kind: "drive_file".into(),
					resource_id: row.entry_id,
				}),
				StateBatchRow::Registry(row) => registry.push(row),
				StateBatchRow::Remote(row) => remote.push(row),
				StateBatchRow::Snapshot(row) => snapshots.push(row),
				StateBatchRow::Received(row) => received.push(row),
				StateBatchRow::Core(row) => core_runs.push(row),
				StateBatchRow::Memory(row) => memory.push(row),
				StateBatchRow::App(row) => app_readers.push(row),
				StateBatchRow::Binding(row) => bindings.push(row),
				StateBatchRow::Semantic(row) => semantic.push(row),
			}
		}
		let mut newly_asked = BTreeSet::new();
		for task in &tasks {
			let key = (task.id, task.thread_id);
			self.read_lookups.tasks.asked.insert(key);
			self.read_lookups.tasks.found.insert(key, task.clone());
			let output = (task.thread_id, "task".to_owned(), task.id);
			if self.read_lookups.producers.asked.insert(output.clone()) {
				self.read_lookups.grants.asked.insert(output.clone());
				newly_asked.insert(output);
			}
		}
		run_outputs.sort_by_key(|row| row.run_id);
		for row in run_outputs {
			let key = (row.thread_id, row.resource_kind, row.resource_id);
			if newly_asked.contains(&key) {
				self.read_lookups
					.producers
					.found
					.entry(key)
					.or_default()
					.push(row.run_id);
			}
		}
		grant_outputs.sort_by_key(|row| row.grant_id);
		for row in grant_outputs {
			let key = (row.thread_id, row.resource_kind, row.resource_id);
			if newly_asked.contains(&key) {
				self.read_lookups
					.grants
					.found
					.entry(key)
					.or_default()
					.push(row.grant_id);
			}
		}
		sources.sort_by(|a, b| {
			(&a.resource_kind, a.resource_id).cmp(&(&b.resource_kind, b.resource_id))
		});
		registry
			.sort_by(|a, b| (&a.entry_id, &a.entry_version).cmp(&(&b.entry_id, &b.entry_version)));
		remote.sort_by(|a, b| {
			(&a.node_id, &a.entry_id, &a.entry_version, &a.digest).cmp(&(
				&b.node_id,
				&b.entry_id,
				&b.entry_version,
				&b.digest,
			))
		});
		semantic.sort_by_key(|row| (row.entry_id, row.revision));
		let area_ids: Vec<_> = core_runs.iter().filter_map(|row| row.area_id).collect();
		let mut areas = BTreeMap::new();
		for area in crate::apps::execution::repositories::sessions::areas(self, &area_ids).await? {
			areas.insert(area.id, area);
		}
		let mut wanted = early_definitions.clone();
		wanted.extend(late_definitions);
		wanted.extend(
			registry
				.iter()
				.map(|row| (row.entry_id.clone(), row.entry_version.clone())),
		);
		for row in &snapshots {
			if let Some(snapshot) = row.context.get("binding_snapshot") {
				snapshot_definitions(snapshot, &self.node_id, &mut wanted);
			}
		}
		let missing: BTreeSet<_> = wanted.difference(&early_definitions).cloned().collect();
		let mut definitions = Loaded {
			asked: wanted,
			..Loaded::default()
		};
		for entry in early_rows {
			let key = (entry.id, entry.version);
			if early_definitions.contains(&key) {
				definitions.found.insert(key, entry.metadata);
			}
		}
		if !missing.is_empty() {
			let entries = self.load_state_definitions(&missing).await?;
			for entry in entries {
				let key = (entry.id, entry.version);
				if missing.contains(&key) {
					definitions.found.insert(key, entry.metadata);
				}
			}
		}
		let mut rows = StateRows {
			authority: self.authority_context(),
			epoch: self.tx.lock_epoch(),
			tasks: BTreeMap::new(),
			source_tasks: Loaded::default(),
			source_messages: Loaded::default(),
			source_conversations: Loaded::default(),
			source_attachments: Loaded::default(),
			outputs: Loaded::default(),
			remote_outputs: Loaded::default(),
			runs: runs
				.iter()
				.map(|run| ((run.id, run.thread_id), run.clone()))
				.collect(),
			sources: runs.iter().map(|run| (run.id, Vec::new())).collect(),
			ledgers: runs
				.iter()
				.map(|run| {
					let inputs = run_inputs
						.iter()
						.filter(|row| row.run_id == run.id)
						.map(|row| (row.resource_kind.clone(), row.resource_id, row.walk.clone()));
					let outputs = own_outputs
						.iter()
						.filter(|row| row.run_id == run.id)
						.map(|row| (row.resource_kind.clone(), row.resource_id));
					crate::apps::identity::services::run_inputs::ledger_from_rows(
						run.id, inputs, outputs,
					)
					.map(|ledger| (run.id, ledger))
				})
				.collect::<crate::Result<_>>()?,
			publication_producers,
			registry_reads: runs.iter().map(|run| (run.id, Vec::new())).collect(),
			definitions,
			catalog_restrictions: None,
			catalog_documents: None,
			installations: Loaded::default(),
			revisions: Loaded::default(),
			remote_reads: runs.iter().map(|run| (run.id, Vec::new())).collect(),
			binding_runs: bindings.into_iter().map(|row| row.run_id).collect(),
			memory_reads: memory.into_iter().map(|row| row.run_id).collect(),
			app_reads: app_readers.into_iter().map(|row| row.run_id).collect(),
			semantic_reads: runs.iter().map(|run| (run.id, Vec::new())).collect(),
			received: runs.iter().map(|run| (run.id, None)).collect(),
			core_execution_scopes: runs.iter().map(|run| (run.id, None)).collect(),
			snapshots: runs.iter().map(|run| (run.id, None)).collect(),
			humans: runs
				.iter()
				.map(|run| ((run.id, run.thread_id), Vec::new()))
				.collect(),
		};
		for task in tasks {
			rows.tasks.insert((task.id, task.thread_id), task);
		}
		for human in humans {
			if let Some(items) = rows.humans.get_mut(&(human.run_id, human.thread_id)) {
				items.push(human);
			}
		}
		for source in sources {
			if let Some(items) = rows.sources.get_mut(&source.run_id) {
				items.push((source.thread_id, source.resource_kind, source.resource_id));
			}
		}
		for read in registry {
			if let Some(items) = rows.registry_reads.get_mut(&read.run_id) {
				items.push(read);
			}
		}
		for read in remote {
			if let Some(items) = rows.remote_reads.get_mut(&read.run_id) {
				items.push(read);
			}
		}
		for row in semantic {
			if let Some(items) = rows.semantic_reads.get_mut(&row.run_id) {
				items.push((row.entry_id, row.revision));
			}
		}
		for row in received {
			if let Some(value) = rows.received.get_mut(&row.id) {
				*value = Some((row.source_node, row.grant_id, row.node));
			}
		}
		for core in core_runs {
			if let Some(value) = rows.core_execution_scopes.get_mut(&core.run_id) {
				*value = Some(core.area_id.and_then(|id| areas.get(&id).cloned()));
			}
		}
		for snapshot in snapshots {
			if let Some(value) = rows.snapshots.get_mut(&snapshot.id) {
				*value = snapshot.context.get("binding_snapshot").cloned();
			}
		}
		let tasks: Vec<_> = rows.tasks.values().cloned().collect();
		let sources: Vec<_> = rows.sources.values().flatten().cloned().collect();
		self.read_lookups.state = Some(rows);
		self.prepare_state_tasks(&tasks).await?;
		self.prepare_state_sources(&sources).await
	}

	/// Keep raw rows for the rest of the state or Thread page. A provenance
	/// walk can discard its own lookups before the next event is checked.
	pub(crate) async fn prepare_state_sources(&mut self, sources: &[RecordedRead]) -> Result<()> {
		if !self.has_state_preload() {
			return Ok(());
		}
		self.prepare_read_sources(sources).await?;
		let loaded = &mut self.read_lookups;
		if let Some(rows) = loaded.state.as_mut() {
			rows.source_tasks.merge(&loaded.tasks);
			rows.source_messages.merge(&loaded.messages);
			rows.source_conversations.merge(&loaded.conversations);
			rows.source_attachments.merge(&loaded.attachments);
			rows.outputs.merge(&loaded.producers);
			rows.remote_outputs.merge(&loaded.grants);
		}
		Ok(())
	}

	fn walk_sources(&mut self) -> &mut WalkSources {
		let epoch = self.tx.lock_epoch();
		let rows = &mut self.read_lookups.sources;
		if rows.epoch != epoch || rows.tenant != self.identity.tenant {
			*rows = WalkSources {
				tenant: self.identity.tenant.clone(),
				epoch,
				..Default::default()
			};
		}
		rows
	}

	pub(crate) fn walk_drive_source(&mut self, id: Uuid) -> Option<Option<DriveSource>> {
		if self.checking_reads.is_idle() || !self.read_lookups.walking() {
			return None;
		}
		self.walk_sources().drive_files.get(&id)
	}

	pub(super) fn drive_checks(&mut self) -> &mut BTreeMap<String, std::sync::Arc<NodeChecks>> {
		&mut self.walk_sources().drive_checks
	}

	async fn prepare_drive_sources(&mut self, sources: &[RecordedRead]) -> Result<()> {
		let files = &self.walk_sources().drive_files;
		let mut wanted: BTreeSet<_> = sources
			.iter()
			.filter(|(_, kind, id)| kind == "drive_file" && !files.asked.contains(id))
			.map(|(_, _, id)| *id)
			.collect();
		// A Task Plan read walks once per Participant and shares these rows
		// between the walks (ADR 0116).
		if let Some(plan) = self.plan_sources() {
			wanted.retain(|id| !plan.files.contains_key(id));
		}
		for chunk in wanted.into_iter().collect::<Vec<_>>().chunks(512) {
			let loaded = load_sources(self.tx.as_mut(), &self.identity.tenant, chunk).await?;
			if let Some(plan) = self.plan_sources() {
				plan.files
					.extend(loaded.iter().map(|entry| (entry.id, entry.clone())));
			}
			let files = &mut self.walk_sources().drive_files;
			files.asked.extend(chunk.iter().copied());
			files
				.found
				.extend(loaded.into_iter().map(|entry| (entry.id, entry)));
		}
		Ok(())
	}

	pub(crate) fn walk_run(
		&mut self,
		id: Uuid,
		thread: Uuid,
	) -> Option<Option<domain::RunMetadata>> {
		self.walk_sources().runs.get(&(id, thread))
	}

	/// Only prefetch direct dependencies of this Run. Preserve the metadata
	/// projection from #1603 on every hit or miss.
	async fn prepare_walk_records(&mut self, sources: &[RecordedRead]) -> Result<()> {
		const CHUNK: usize = 512;
		let rows = self.walk_sources();
		let mut runs = BTreeSet::new();
		for (thread, kind, id) in sources {
			let key = (*id, *thread);
			if kind.as_str() == "run" && rows.runs.asked.insert(key) {
				runs.insert(*id);
			}
		}
		for chunk in runs.into_iter().collect::<Vec<_>>().chunks(CHUNK) {
			let query = Query::select()
				.columns(crate::database::RUN_METADATA_COLUMNS.iter().copied())
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("tenant").eq(Expr::value(&self.identity.tenant)))
				.and_where(Expr::col("id").is_in(chunk.iter().copied().map(Expr::value)))
				.to_string(PostgresQueryBuilder);
			let loaded: Vec<domain::RunMetadata> = crate::database::query_as(&query)
				.fetch_all(&mut **self.tx)
				.await?;
			for row in loaded {
				if let Some(plan) = self.plan_sources() {
					plan.runs.insert((row.id, row.thread_id), row.clone());
				}
				self.read_lookups
					.sources
					.runs
					.found
					.insert((row.id, row.thread_id), row);
			}
		}
		Ok(())
	}

	/// Load what these recorded reads will ask for, in one statement per table.
	/// Each row still goes through the same policy checks as a single read.
	pub(crate) async fn prepare_walk_sources(&mut self, sources: &[RecordedRead]) -> Result<()> {
		if self.read_lookups.walking() {
			self.prepare_drive_sources(sources).await?;
		}
		// The state preload already includes each source and its outputs. A walk
		// must still authorize them, but it need not load the same rows again.
		if self.current_state_rows().is_some_and(|rows| {
			sources.iter().all(|(thread, kind, id)| {
				let key = (*id, *thread);
				match kind.as_str() {
					"task" => rows.source_tasks.get(&key).is_some(),
					"message" => rows.source_messages.get(&key).is_some(),
					"conversation" => rows.source_conversations.get(&key).is_some(),
					"attachment" => rows.source_attachments.get(&key).is_some(),
					_ => true,
				}
			})
		}) {
			return Ok(());
		}
		if self.read_lookups.walking() {
			if self.plan_sources().is_some() {
				self.prepare_plan_sources(sources).await?;
			}
			self.prepare_walk_records(sources).await?;
		}
		self.prepare_read_sources(sources).await
	}

	/// Seed just the requested keys. Walking a small dependency set must not
	/// copy the growing set of all sources seen by earlier Participants.
	async fn prepare_plan_sources(&mut self, sources: &[RecordedRead]) -> Result<()> {
		self.walk_sources();
		let walk = &mut self.read_lookups;
		let Some(plan) = walk.plan.as_ref() else {
			return Ok(());
		};
		let mut files = BTreeSet::new();
		for (thread, kind, id) in sources {
			let key = (*id, *thread);
			match kind.as_str() {
				"run" => walk.sources.runs.reuse(key, &plan.runs),
				"task" => walk.tasks.reuse(key, &plan.tasks),
				"message" => walk.messages.reuse(key, &plan.messages),
				"drive_file" if !plan.files.contains_key(id) => {
					files.insert(*id);
				}
				_ => {}
			}
		}
		if !files.is_empty() {
			let rows = load_sources(
				self.tx.as_mut(),
				&self.identity.tenant,
				&files.into_iter().collect::<Vec<_>>(),
			)
			.await?;
			if let Some(plan) = self.plan_sources() {
				plan.files.extend(rows.into_iter().map(|row| (row.id, row)));
			}
		}
		Ok(())
	}

	pub(crate) async fn prepare_read_sources(&mut self, sources: &[RecordedRead]) -> Result<()> {
		let of_kind = |kind: &str| -> Vec<Recorded> {
			sources
				.iter()
				.filter(|(_, source, _)| source == kind)
				.map(|(thread, _, id)| (*id, *thread))
				.collect()
		};
		let mut messages = of_kind("message");
		let attachments = of_kind("attachment");
		let wanted = unasked(&mut self.read_lookups.attachments, attachments.clone());
		if !wanted.is_empty() {
			let (sql, values) = Query::select()
				.columns(["id", "thread_id", "message_id"].map(Alias::new))
				.from(Alias::new("channel_attachments"))
				.and_where(Expr::col("id").is_in(wanted.into_iter().map(Expr::value)))
				.and_where(Expr::col("message_id").is_not_null())
				.build(PostgresQueryBuilder);
			let rows: Vec<AttachmentMessage> = self.fetch_rows(&sql, values).await?;
			for row in rows {
				messages.push((row.message_id, row.thread_id));
				self.read_lookups
					.attachments
					.found
					.insert((row.id, row.thread_id), row.message_id);
			}
		}
		let tasks = of_kind("task");
		let mut outputs: Vec<Output> = tasks
			.iter()
			.map(|(id, thread)| (*thread, "task".to_owned(), *id))
			.collect();
		let wanted = unasked(&mut self.read_lookups.tasks, tasks);
		if !wanted.is_empty() {
			for task in Task::read_many_in(&mut **self.tx, &wanted).await? {
				if let Some(plan) = self.plan_sources() {
					plan.tasks.insert((task.id, task.thread_id), task.clone());
				}
				self.read_lookups
					.tasks
					.found
					.insert((task.id, task.thread_id), task);
			}
		}
		outputs.extend(
			attachments
				.into_iter()
				.map(|(id, thread)| (thread, "attachment".to_owned(), id)),
		);
		outputs.extend(
			messages
				.iter()
				.map(|(id, thread)| (*thread, "message".to_owned(), *id)),
		);
		let wanted = unasked(&mut self.read_lookups.messages, messages);
		if !wanted.is_empty() {
			for message in Message::read_many_in(&mut **self.tx, &wanted).await? {
				if let Some(plan) = self.plan_sources() {
					plan.messages
						.insert((message.id, message.thread_id), message.clone());
				}
				self.read_lookups
					.messages
					.found
					.insert((message.id, message.thread_id), message);
			}
		}
		let wanted = unasked(
			&mut self.read_lookups.conversations,
			of_kind("conversation"),
		);
		if !wanted.is_empty() {
			for conversation in Conversation::read_many_in(&mut **self.tx, &wanted).await? {
				self.read_lookups
					.conversations
					.found
					.insert((conversation.id, conversation.thread_id), conversation);
			}
		}
		self.prepare_outputs(outputs).await
	}

	/// Load which Runs and Remote Grants produced these outputs. Ascending order
	/// within each output matches the single-output readers.
	async fn prepare_outputs(&mut self, outputs: Vec<Output>) -> Result<()> {
		let wanted: Vec<Output> = outputs
			.into_iter()
			.filter(|key| self.read_lookups.producers.asked.insert(key.clone()))
			.collect();
		if wanted.is_empty() {
			return Ok(());
		}
		let threads: BTreeSet<Uuid> = wanted.iter().map(|(thread, _, _)| *thread).collect();
		let kinds: BTreeSet<&str> = wanted.iter().map(|(_, kind, _)| kind.as_str()).collect();
		let ids: BTreeSet<Uuid> = wanted.iter().map(|(_, _, id)| *id).collect();
		for key in &wanted {
			self.read_lookups.grants.asked.insert(key.clone());
		}
		if self.has_state_preload() {
			let selection = |table: &str, owner: &str, remote: bool| {
				let mut query = Query::select();
				query
					.columns(["thread_id", "resource_kind", "resource_id"].map(Alias::new))
					.expr_as(Expr::col(Alias::new(owner)), Alias::new("owner"))
					.expr_as(Expr::value(remote).cast_as("bool"), Alias::new("remote"))
					.from(Alias::new(table))
					.and_where(Expr::col("tenant").eq(Expr::value(&self.identity.tenant)))
					.and_where(
						Expr::col("thread_id").is_in(threads.iter().copied().map(Expr::value)),
					)
					.and_where(
						Expr::col("resource_kind").is_in(kinds.iter().copied().map(Expr::value)),
					)
					.and_where(
						Expr::col("resource_id").is_in(ids.iter().copied().map(Expr::value)),
					);
				query
			};
			let mut query = selection("authorization_run_outputs", "run_id", false);
			query.union_all(selection("authorization_remote_outputs", "grant_id", true));
			let (sql, values) = query.build(PostgresQueryBuilder);
			let mut rows: Vec<StateProducedOutput> = self.fetch_rows(&sql, values).await?;
			rows.sort_by_key(|row| row.owner);
			for row in rows {
				let loaded = if row.remote {
					&mut self.read_lookups.grants
				} else {
					&mut self.read_lookups.producers
				};
				loaded
					.found
					.entry((row.thread_id, row.resource_kind, row.resource_id))
					.or_default()
					.push(row.owner);
			}
		} else {
			for (table, owner, into_grants) in [
				("authorization_run_outputs", "run_id", false),
				("authorization_remote_outputs", "grant_id", true),
			] {
				let (sql, values) = Query::select()
					.columns(["thread_id", "resource_kind", "resource_id"].map(Alias::new))
					.expr_as(Expr::col(Alias::new(owner)), Alias::new("owner"))
					.from(Alias::new(table))
					.and_where(Expr::col("tenant").eq(Expr::value(&self.identity.tenant)))
					.and_where(
						Expr::col("thread_id").is_in(threads.iter().copied().map(Expr::value)),
					)
					.and_where(
						Expr::col("resource_kind").is_in(kinds.iter().copied().map(Expr::value)),
					)
					.and_where(Expr::col("resource_id").is_in(ids.iter().copied().map(Expr::value)))
					.order_by(Alias::new(owner), Order::Asc)
					.build(PostgresQueryBuilder);
				let rows: Vec<ProducedOutput> = self.fetch_rows(&sql, values).await?;
				for row in rows {
					let lookups = &mut self.read_lookups;
					let loaded = if into_grants {
						&mut lookups.grants
					} else {
						&mut lookups.producers
					};
					loaded
						.found
						.entry((row.thread_id, row.resource_kind, row.resource_id))
						.or_default()
						.push(row.owner);
				}
			}
		}
		// Combined system notices carry contributing Runs in `relay_runs` without
		// recording false ownership rows in `authorization_run_outputs`.
		// orm-query-exception: batched relay_runs preload across threads/kinds/ids for visibility.
		let (sql, values) = Query::select()
			.columns(["thread_id", "resource_kind", "resource_id", "relay_runs"].map(Alias::new))
			.from(Alias::new("authorization_publications"))
			.and_where(Expr::col("tenant").eq(Expr::value(&self.identity.tenant)))
			.and_where(Expr::col("thread_id").is_in(threads.iter().copied().map(Expr::value)))
			.and_where(Expr::col("resource_kind").is_in(kinds.iter().copied().map(Expr::value)))
			.and_where(Expr::col("resource_id").is_in(ids.iter().copied().map(Expr::value)))
			.and_where(Expr::col("relay_runs").is_not_null())
			.build(PostgresQueryBuilder);
		let relays: Vec<PublicationRelays> = self.fetch_rows(&sql, values).await?;
		for row in relays {
			let entry = self
				.read_lookups
				.producers
				.found
				.entry((row.thread_id, row.resource_kind, row.resource_id))
				.or_default();
			entry.extend(row.relay_runs);
			entry.sort_unstable();
			entry.dedup();
		}
		Ok(())
	}

	async fn fetch_rows<T: serde::de::DeserializeOwned>(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
	) -> Result<Vec<T>> {
		self.tx
			.native_mut()
			.fetch_all(sql, convert_values(values))
			.await?
			.into_iter()
			.map(|row| {
				serde_json::from_value(reinhardt::db::orm::QueryRow::from_backend_row(row).data)
					.map_err(Into::into)
			})
			.collect()
	}
}
