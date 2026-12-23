use super::*;
use crate::{
	OutsideTx,
	outside_tx::Within,
	ports::{
		EmbeddingProvider, VectorIndex,
		generation::dispatch::{
			DispatchVisibility, GenerationDispatchRepository, GenerationDispatchSettlement,
		},
		semantic::{
			remote_journal::{JournalRepository, JournalScope},
			retrieval::SemanticRetrievalSession,
		},
	},
	semantic::retrieval,
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	Message, Task,
	federation::execution::{Description, Inspection, home::HomeBinding},
	generation::{
		dispatch::{FinalizeInput, Record as DispatchRecord},
		remote::{Finalization, Reserved, Usage},
	},
	semantic::{
		EmbeddingConfig, Source, VectorConfig,
		indexing::IndexingSpec,
		mutations::{Entry, Index},
		remote::{
			Boundary, InputRead, Provider, SourceRead,
			journal::{Attempt, Record as JournalRecord},
		},
		results::SearchResult,
	},
};
use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use rstest::rstest;
use serde_json::Value;
use std::sync::{Arc, Mutex};
use uuid::Uuid;
type Trace = Arc<Mutex<Vec<&'static str>>>;
struct NoEffects;
#[async_trait]
impl GenerationDispatchRepository for NoEffects {
	fn node_id(&self) -> &str {
		"aidash://home"
	}
	async fn prepare(&self, _: &Input, _: &str, _: &str) -> Result<()> {
		panic!("unexpected prepare effect in disclosure scenario")
	}
	async fn record(&self, _: Uuid) -> Result<Option<DispatchRecord>> {
		panic!("unexpected record effect in disclosure scenario")
	}
	async fn admit(&self, _: &Input, _: &[Reserved]) -> Result<u64> {
		panic!("unexpected admit effect in disclosure scenario")
	}
	async fn finalize(&self, _: Uuid, _: &str, _: &str, _: &Value) -> Result<u64> {
		panic!("unexpected finalize effect in disclosure scenario")
	}
	async fn begin_visibility(&self) -> Result<Box<dyn DispatchVisibility>> {
		panic!("unexpected begin_visibility effect in disclosure scenario")
	}
	async fn mark_peer_finalized(&self, _: Uuid) -> Result<()> {
		panic!("unexpected mark_peer_finalized effect in disclosure scenario")
	}
}
#[async_trait]
impl GenerationDispatchSettlement for NoEffects {
	async fn local(&self, _: &Usage, _: &Finalization) -> Result<()> {
		panic!("unexpected local effect in disclosure scenario")
	}
	async fn peer(&self, _: &str, _: &FinalizeInput) -> Result<bool> {
		panic!("unexpected peer effect in disclosure scenario")
	}
}
async fn run_search(repo: &Repository, node: &str, op: Operation) -> Result<Receipt> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| search(outside, repo, node, op).await,
	))
	.await
}

#[async_trait]
impl EmbeddingProvider for NoEffects {
	async fn embed(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &aidash_domain::semantic::EmbeddingConfig,
		_: aidash_domain::semantic::EmbeddingInput<'_>,
	) -> Result<aidash_domain::semantic::Embedding> {
		panic!("unexpected embed effect in disclosure scenario")
	}
}
#[async_trait]
impl VectorIndex for NoEffects {
	async fn ensure_collection(
		&self,
		_: &aidash_domain::semantic::VectorConfig,
		_: &str,
		_: usize,
	) -> Result<()> {
		panic!("unexpected ensure_collection effect in disclosure scenario")
	}
	async fn upsert(
		&self,
		_: &aidash_domain::semantic::VectorConfig,
		_: &str,
		_: uuid::Uuid,
		_: &[f32],
		_: serde_json::Value,
	) -> Result<()> {
		panic!("unexpected upsert effect in disclosure scenario")
	}
	async fn delete_point(
		&self,
		_: &aidash_domain::semantic::VectorConfig,
		_: &str,
		_: uuid::Uuid,
	) -> Result<()> {
		panic!("unexpected delete_point effect in disclosure scenario")
	}
	async fn delete_collection(
		&self,
		_: &aidash_domain::semantic::VectorConfig,
		_: &str,
	) -> Result<()> {
		panic!("unexpected delete_collection effect in disclosure scenario")
	}
	async fn query(
		&self,
		_: &aidash_domain::semantic::VectorConfig,
		_: &str,
		_: &[f32],
		_: aidash_domain::semantic::VectorFilter<'_>,
		_: usize,
	) -> Result<Vec<aidash_domain::semantic::Point>> {
		panic!("unexpected query effect in disclosure scenario")
	}
	async fn present(
		&self,
		_: &aidash_domain::semantic::VectorConfig,
		_: &str,
		_: &str,
		_: &[uuid::Uuid],
	) -> Result<bool> {
		panic!("unexpected present effect in disclosure scenario")
	}
}
fn task() -> Task {
	serde_json::from_value(json!({"id":Uuid::from_u128(1),"thread_id":Uuid::from_u128(2),"title":"title","description":"intent","status":"OPEN","requirements":{},"owner":null,"created_by":"requester","dependencies":[],"parent_id":null,"revision":7,"created_at":"2026-10-04T00:00:00Z"})).unwrap()
}
fn message() -> Message {
	Message {
		causing_event: None,
		dedup_key: None,
		trace_id: None,
		id: Uuid::from_u128(5),
		thread_id: task().thread_id,
		sender: "requester".into(),
		content: "input text".into(),
		completion: None,
		idempotency_key: None,
		created_at: Utc.timestamp_opt(0, 0).unwrap(),
		run_id: None,
	}
}
fn operation() -> Operation {
	let inputs = vec![InputRead {
		id: message().id,
		sequence: 1,
		digest: content_digest(&message().content),
	}];
	Operation {
		id: Uuid::from_u128(10),
		home_node: "aidash://home".into(),
		grant_id: Uuid::from_u128(3),
		admission_id: Uuid::from_u128(4),
		boundary: Boundary {
			step: 0,
			input_sequence: 1,
			task_revision: task().revision,
			inputs_digest: digest(&json!(inputs)),
		},
		inputs,
		query: "input text\ntitle\nintent".into(),
		max_tokens: 8192,
		metadata: json!({}),
	}
}
fn binding() -> Binding {
	Binding::RequiredHome {
		native: None,
		home_lineage: vec![],
		execution_lineage: vec![],
		version: 1,
		index_revision: 9,
		index_digest: "index".into(),
		embedding: Box::new(Provider {
			node_id: "aidash://home".into(),
			entry: aidash_domain::registry::EntityRef {
				id: "embedding".into(),
				version: "1".into(),
			},
			digest: "provider".into(),
			configuration_digest: "configuration".into(),
		}),
	}
}
fn description() -> Description {
	let mut agent = crate::test_support::agent("agent");
	agent.config["model"] = json!({"id":"model","version":"1.0.0"});
	let inspection = Inspection {
		task_model: None,
		node_id: "aidash://receiver".into(),
		authority_digest: "authority".into(),
		binding_snapshot: crate::test_support::resolve("aidash://receiver", &agent, true, vec![]),
		agent,
		definitions: vec![],
		generation: None,
		lineage: vec![],
		semantic_memory: 0,
	};
	Description {
		node_handoff: None,
		authorization_details: Vec::new(),
		grant_id: operation().grant_id,
		source_node: "aidash://home".into(),
		target_node: "aidash://receiver".into(),
		source_tenant: "tenant".into(),
		source_subject: "requester".into(),
		task: task(),
		inspection,
		expires_at: Utc.timestamp_opt(3600, 0).unwrap(),
		semantic: binding(),
	}
}
fn spec() -> IndexingSpec {
	IndexingSpec {
		embedding: EmbeddingConfig {
			provider: "openai_compatible".into(),
			endpoint: "https://embedding.invalid".into(),
			provider_credential: None,
			model: "embedding".into(),
			model_version: "1".into(),
			dimensions: 2,
			inputs: [aidash_domain::semantic::EmbeddingInputKind::Text]
				.into_iter()
				.collect(),
		},
		vector: VectorConfig {
			provider: "postgres".into(),
			endpoint: "https://vector.invalid".into(),
			credential_env: None,
		},
		enabled: true,
		auto_context: true,
		max_sources: 16,
		max_results: 4,
		max_result_tokens: 8192,
		max_input_bytes: 32768,
		max_image_bytes: 8 * 1024 * 1024,
		max_images: 256,
	}
}
fn index() -> Index {
	Index {
		thread_id: task().thread_id,
		tenant: "tenant".into(),
		revision: 9,
		spec: json!(spec()),
		collection: "collection".into(),
		updated_at: Utc.timestamp_opt(0, 0).unwrap(),
	}
}
fn cached_receipt(candidate_digest: &str) -> Receipt {
	Receipt {
		memory: None,
		operation_id: operation().id,
		operation_digest: operation().digest().unwrap(),
		home_node: operation().home_node,
		tenant: "tenant".into(),
		thread_id: task().thread_id,
		grant_id: operation().grant_id,
		admission_id: operation().admission_id,
		executor: "aidash://receiver/agents/agent@1.0.0".into(),
		binding: binding(),
		retrieved_at: Utc.timestamp_opt(0, 0).unwrap(),
		query_truncated: false,
		candidate_digest: candidate_digest.into(),
		sources: vec![],
		result: SearchResult {
			thread_id: task().thread_id,
			index_revision: 9,
			model: "embedding".into(),
			model_version: "1".into(),
			matches: vec![],
			estimated_tokens: 1,
			truncated: false,
			unconfirmed: vec![],
		},
		estimated_tokens: 2,
	}
}
struct EmptyRetrieval;
impl crate::ports::authorization::visibility::RowOutcome for EmptyRetrieval {}
#[async_trait]
impl SemanticRetrievalSession for EmptyRetrieval {
	async fn thread(&mut self, thread: Uuid, action: &str) -> Result<()> {
		assert_eq!(thread, task().thread_id);
		assert_eq!(action, "semantic.search");
		Ok(())
	}
	async fn index(&mut self, _: Uuid) -> Result<Index> {
		Ok(index())
	}
	async fn configured(&mut self, _: Uuid) -> Result<Option<Index>> {
		panic!("unexpected configured effect in disclosure scenario")
	}
	async fn candidates(&mut self, _: Uuid) -> Result<Vec<Entry>> {
		Ok(vec![])
	}
	async fn permits(&mut self, _: &Entry, _: &str) -> Result<bool> {
		panic!("unexpected permits effect in disclosure scenario")
	}
	async fn source(&mut self, _: Uuid, _: &Source) -> Result<Option<String>> {
		panic!("unexpected source effect in disclosure scenario")
	}
	async fn digest(&mut self, _: Uuid) -> Result<String> {
		panic!("unexpected digest effect in disclosure scenario")
	}
	async fn prepare_embed(
		&mut self,
		_: Uuid,
		_: &EmbeddingConfig,
		_: &str,
		_: Option<Uuid>,
	) -> Result<Box<dyn crate::ports::semantic::embedding::PendingEmbedding>> {
		panic!("unexpected embed effect in disclosure scenario")
	}
}
struct Journal {
	native: Option<NativeFixture>,
	trace: Trace,
	record: Arc<Mutex<JournalRecord>>,
	/// A receipt another search stores just before this one expires the cache.
	superseded_by: Mutex<Option<Receipt>>,
}
impl Journal {
	fn new(trace: Trace) -> Self {
		let op = operation();
		let operation_digest = op.digest().unwrap();
		Self {
			native: None,
			trace,
			superseded_by: Mutex::default(),
			record: Arc::new(Mutex::new(JournalRecord {
				id: op.id,
				home_node: op.home_node,
				grant_id: op.grant_id,
				admission_id: op.admission_id,
				digest: operation_digest,
				binding: json!({"operation":operation(),"semantic":binding()}),
				state: "WAITING".into(),
				cycle: 0,
				failures: 0,
				attempt_id: None,
				fence: 0,
				lease_until: None,
				next_attempt: None,
				error: None,
				receipt: None,
			})),
		}
	}
}
struct JournalLease {
	native: Option<NativeFixture>,
	pending: Option<aidash_domain::semantic::remote::NativeContext>,
	working: JournalRecord,
	trace: Trace,
	record: Arc<Mutex<JournalRecord>>,
}
#[async_trait]
impl JournalRepository for Journal {
	fn with_scope<'o>(
		&'o self,
		_outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn JournalScope,
					Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.trace.lock().unwrap().push("journal");
			let mut lease = JournalLease {
				native: self.native.clone(),
				pending: None,
				working: self.record.lock().unwrap().clone(),
				trace: self.trace.clone(),
				record: self.record.clone(),
			};
			let result = work(&mut lease, std::marker::PhantomData).await;
			if result.is_ok() {
				if let Some(context) = lease.pending {
					let native = lease.native.as_ref().unwrap();
					if native.fault == "commit" {
						return Err(Error::Internal("injected commit failure".into()));
					}
					native.recorded.lock().unwrap().push(context);
				}
				*lease.record.lock().unwrap() = lease.working;
			}
			result
		})
	}
	async fn bound(&self, _: Uuid) -> Result<JournalRecord> {
		panic!("search does not separately reread journal binding")
	}
	async fn expire_cached(&self, id: Uuid, fence: i64) -> Result<()> {
		assert_eq!(id, operation().id);
		self.trace.lock().unwrap().push("expire_cache");
		let mut record = self.record.lock().unwrap();
		if let Some(newer) = self.superseded_by.lock().unwrap().take() {
			// Another search refreshed the cache between the claim and this write.
			record.fence += 1;
			record.receipt = Some(json!(newer));
		}
		if record.fence == fence {
			record.state = "WAITING".into();
			record.receipt = None;
		}
		Ok(())
	}
	async fn save(
		&self,
		outside: &mut OutsideTx,
		attempt: &Attempt,
		receipt: &Receipt,
		corpus_digest: &str,
	) -> Result<()> {
		crate::semantic::remote_journal::complete(self, outside, attempt, receipt, corpus_digest)
			.await
	}
}
#[async_trait]
impl JournalScope for JournalLease {
	async fn insert_binding(&mut self, op: &Operation, digest: &str, value: &Value) -> Result<()> {
		assert_eq!(op.id, operation().id);
		assert_eq!(digest, self.working.digest);
		assert_eq!(*value, self.working.binding);
		Ok(())
	}
	async fn shared(&mut self, _: Uuid) -> Result<JournalRecord> {
		Ok(self.working.clone())
	}
	async fn locked(&mut self, _: Uuid) -> Result<JournalRecord> {
		Ok(self.working.clone())
	}
	async fn clock(&mut self) -> Result<DateTime<Utc>> {
		Ok(Utc.timestamp_opt(0, 0).unwrap())
	}
	async fn expire_attempt(&mut self, _: Uuid) -> Result<()> {
		panic!("unexpected expire_attempt effect in disclosure scenario")
	}
	async fn wait_expired(
		&mut self,
		_: Uuid,
		_: i32,
		_: Option<i64>,
		_: &str,
		_: &str,
	) -> Result<()> {
		panic!("unexpected wait_expired effect in disclosure scenario")
	}
	async fn activate(&mut self, _: Uuid, attempt: &Attempt, _: &JournalRecord) -> Result<()> {
		self.trace.lock().unwrap().push("claim");
		let r = &mut self.working;
		r.state = "ACTIVE".into();
		r.attempt_id = Some(attempt.id);
		r.fence = attempt.fence;
		Ok(())
	}
	async fn current(&mut self, attempt: &Attempt) -> Result<JournalRecord> {
		let r = self.working.clone();
		assert_eq!(r.attempt_id, Some(attempt.id));
		assert_eq!(r.fence, attempt.fence);
		Ok(r)
	}
	async fn dispatched(&mut self, _: &Attempt, _: &Value) -> Result<u64> {
		panic!("unexpected dispatched effect in disclosure scenario")
	}
	async fn record_source(&mut self, receipt: &Receipt, source: &SourceRead) -> Result<()> {
		assert!(receipt.binding.native().is_some());
		assert_eq!(source.entry_id, Uuid::from_u128(90));
		assert_eq!(source.revision, 1);
		assert_eq!(
			source.content_digest,
			content_digest("Ordinary source retained with its exact proof")
		);
		Ok(())
	}
	async fn record_native(&mut self, receipt: &Receipt) -> Result<()> {
		self.pending = receipt.memory.clone();
		Ok(())
	}
	async fn complete_operation(&mut self, receipt: &Receipt, corpus_digest: &str) -> Result<()> {
		assert_eq!(corpus_digest, "home-corpus");
		self.trace.lock().unwrap().push("complete");
		let r = &mut self.working;
		r.state = "READY".into();
		r.receipt = Some(json!(receipt));
		Ok(())
	}
	async fn complete_attempt(&mut self, _: &Attempt) -> Result<()> {
		if self
			.native
			.as_ref()
			.is_some_and(|native| native.fault == "attempt")
		{
			return Err(Error::Internal(
				"injected attempt finalization failure".into(),
			));
		}
		Ok(())
	}
	async fn fail_operation(
		&mut self,
		_: &JournalRecord,
		failures: i32,
		delay: Option<i64>,
		state: &str,
		error: &str,
	) -> Result<()> {
		if error == "context_budget" {
			assert_eq!(state, "PAUSED");
		} else {
			assert!(["unavailable", "pending"].contains(&error), "{error}");
			assert_eq!(state, "WAITING");
		}
		let r = &mut self.working;
		r.state = state.into();
		r.failures = failures;
		r.error = Some(error.into());
		r.next_attempt = delay.map(|secs| Utc.timestamp_opt(secs, 0).unwrap());
		Ok(())
	}
	async fn fail_attempt(&mut self, _: &Attempt, error: &str) -> Result<()> {
		assert!(["context_budget", "unavailable", "pending"].contains(&error));
		Ok(())
	}
	async fn resume_records(&mut self, _: Uuid, _: Uuid) -> Result<Vec<JournalRecord>> {
		panic!("unexpected resume_records effect in disclosure scenario")
	}
	async fn resume_record(&mut self, _: &JournalRecord) -> Result<()> {
		panic!("unexpected resume_record effect in disclosure scenario")
	}
	async fn event(&mut self, _: Uuid, _: &str, _: Value) -> Result<()> {
		panic!("unexpected event effect in disclosure scenario")
	}
}
#[derive(Default)]
struct Authority {
	active: usize,
	opened: usize,
}
struct Repository {
	native: Option<NativeFixture>,
	trace: Trace,
	authority: Arc<Mutex<Authority>>,
	journal: Journal,
	effects: NoEffects,
	denied: Option<&'static str>,
	/// The grant is revoked once this many leases were opened.
	revoked_after: Option<usize>,
	/// Every lease sees another version of native memory.
	memory_changes: bool,
	blocked: bool,
	tenant_embedding: bool,
}
impl Repository {
	fn new() -> Self {
		let trace = Trace::default();
		Self {
			native: None,
			trace: trace.clone(),
			authority: Default::default(),
			journal: Journal::new(trace),
			effects: NoEffects,
			denied: None,
			revoked_after: None,
			memory_changes: false,
			blocked: false,
			tenant_embedding: false,
		}
	}
	fn cached(&self, candidate: &str) {
		let mut r = self.journal.record.lock().unwrap();
		r.state = "READY".into();
		r.receipt = Some(json!(cached_receipt(candidate)));
	}
}
struct Scope<'a> {
	_outside: &'a mut crate::OutsideTx,
	native: Option<NativeFixture>,
	stamp: Option<String>,
	trace: Trace,
	authority: Arc<Mutex<Authority>>,
	denied: Option<&'static str>,
	tenant_embedding: bool,
}
impl Drop for Scope<'_> {
	fn drop(&mut self) {
		self.authority.lock().unwrap().active -= 1;
		self.trace.lock().unwrap().push("drop_lease");
	}
}
#[async_trait]
impl SemanticSearchRepository for Repository {
	type Scope<'a>
		= Scope<'a>
	where
		Self: 'a;
	fn home_node_id(&self) -> &str {
		"aidash://home"
	}
	fn home_address(&self) -> &str {
		"aidash://home"
	}
	fn journal(&self) -> &dyn JournalRepository {
		&self.journal
	}
	fn dispatch(&self) -> &dyn GenerationDispatchRepository {
		&self.effects
	}
	fn settlement(&self) -> &dyn GenerationDispatchSettlement {
		&self.effects
	}
	fn embedding(&self, tenant: &str) -> Box<dyn EmbeddingProvider + '_> {
		assert_eq!(tenant, "tenant", "the Home Tenant performs the embedding");
		Box::new(NoEffects)
	}
	fn vector(&self) -> &dyn VectorIndex {
		&self.effects
	}
	async fn description<'a>(
		&'a self,
		outside: &'a mut crate::OutsideTx,
		node: &str,
		grant: Uuid,
	) -> Result<(Scope<'a>, Description)> {
		assert_eq!(node, "aidash://receiver");
		assert_eq!(grant, operation().grant_id);
		let mut authority = self.authority.lock().unwrap();
		assert_eq!(authority.active, 0);
		self.trace.lock().unwrap().push("description");
		if self
			.revoked_after
			.is_some_and(|leases| authority.opened >= leases)
		{
			return Err(Error::ForbiddenBecause(
				ForbiddenReason::CrossNodeGrantRevoked,
			));
		}
		authority.opened += 1;
		authority.active += 1;
		let mut description = description();
		if let Some(native) = &self.native {
			description.semantic = native.binding.clone();
		}
		if self.denied == Some("disabled") {
			description.semantic = Binding::Disabled {};
		}
		Ok((
			Scope {
				_outside: outside,
				native: self.native.clone(),
				stamp: if self.memory_changes {
					Some(format!("native-{}", authority.opened))
				} else {
					self.native.as_ref().map(|_| "native".into())
				},
				trace: self.trace.clone(),
				authority: self.authority.clone(),
				denied: self.denied,
				tenant_embedding: self.tenant_embedding,
			},
			description,
		))
	}
	async fn native_context(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &str,
		_: Uuid,
		_: &Binding,
		_: &Operation,
		cycle: i32,
		budget: usize,
	) -> Result<Option<aidash_domain::semantic::remote::NativeContext>> {
		assert_eq!(
			self.authority.lock().unwrap().active,
			0,
			"native_context must run outside any open scope"
		);
		self.native
			.as_ref()
			.unwrap()
			.cycles
			.lock()
			.unwrap()
			.push(cycle);
		if self.native.as_ref().unwrap().fault == "pending" {
			return Err(Error::RemoteSemantic(Failure::Pending));
		}
		let context = self.native.as_ref().unwrap().context.clone();
		assert!(
			serde_json::to_vec(&context)?.len() <= budget,
			"fixture context respects retrieval's wire allowance"
		);
		Ok(Some(context))
	}
	async fn verify_operation(&self, node: &str, op: &Operation) -> Result<bool> {
		assert_eq!(node, "aidash://receiver");
		assert_eq!(op.id, operation().id);
		assert_eq!(self.authority.lock().unwrap().active, 1);
		self.trace.lock().unwrap().push("receiver");
		if self.blocked {
			std::future::pending::<()>().await;
		}
		Ok(self.denied != Some("receiver"))
	}
	async fn receiver_reservations(&self, _: &str, _: &Input) -> Result<Vec<Reserved>> {
		panic!("empty candidates must not reserve provider usage")
	}
}
#[async_trait]
impl SemanticSearchScope for Scope<'_> {
	async fn admission_binding(&mut self, grant: Uuid) -> Result<Option<HomeBinding>> {
		assert_eq!(grant, operation().grant_id);
		self.trace.lock().unwrap().push("binding");
		if self.denied == Some("binding") {
			return Ok(None);
		}
		Ok(Some(HomeBinding {
			grant_id: grant,
			admission_id: if self.denied == Some("admission") {
				Uuid::from_u128(99)
			} else {
				operation().admission_id
			},
			task_id: task().id,
			task_revision: task().revision,
			initial_task: json!(task()),
			activated: true,
		}))
	}
	fn disclosure_mode(&mut self, grant: Uuid) -> Result<()> {
		assert_eq!(grant, operation().grant_id);
		self.trace.lock().unwrap().push("worker");
		Ok(())
	}
	async fn disclosure_task(&mut self, _: Uuid) -> Result<Task> {
		let mut task = task();
		if self.denied == Some("revision") {
			task.revision += 1;
		}
		Ok(task)
	}
	async fn input_message(&mut self, thread: Uuid, id: Uuid) -> Result<Message> {
		assert_eq!(thread, task().thread_id);
		assert_eq!(id, message().id);
		let mut value = message();
		if self.denied == Some("input") {
			value.content.push_str(" changed");
		}
		Ok(value)
	}
	async fn index_spec(&mut self, _: Uuid) -> Result<IndexingSpec> {
		let mut value = spec();
		if self.tenant_embedding {
			value.embedding.provider_credential = Some("openrouter".into());
		}
		Ok(value)
	}
	async fn corpus_digest(&mut self, description: &Description) -> Result<String> {
		assert_eq!(description.grant_id, operation().grant_id);
		self.trace.lock().unwrap().push("corpus");
		Ok("home-corpus".into())
	}
	async fn prepare_search(
		&mut self,
		thread: Uuid,
		input: &Search,
		controls: &AgentConfig,
	) -> Result<retrieval::PreparedSearch> {
		assert_eq!(
			input.agent.as_deref(),
			Some(aidash_domain::agent_subject("aidash://receiver", "agent", "1.0.0").as_str())
		);
		assert_eq!(controls.required_model().unwrap().id, "model");
		self.trace.lock().unwrap().push("candidates");
		let mut prepared =
			retrieval::prepare(&mut EmptyRetrieval, thread, input, Some(controls)).await?;
		if let Some(native) = &self.native {
			prepared.result.matches = vec![native.ordinary.clone()];
		}
		Ok(prepared)
	}
	async fn reserve_home(&mut self, _: &Usage) -> Result<Vec<Reserved>> {
		panic!("empty candidates must not debit Home allowance")
	}
	async fn finish_search(
		&mut self,
		_: retrieval::PreparedSearch,
		_: &[f32],
	) -> Result<SearchResult> {
		panic!("empty candidates must not query vectors")
	}
	async fn finish(self, result: Result<Receipt>) -> Result<Receipt> {
		self.trace.lock().unwrap().push(if result.is_ok() {
			"finish_ok"
		} else {
			"finish_denied"
		});
		result
	}
	async fn finish_phase<T: Send>(self, result: Result<T>) -> Result<T> {
		self.trace.lock().unwrap().push(if result.is_ok() {
			"finish_ok"
		} else {
			"finish_denied"
		});
		result
	}
	async fn native_stamp(&mut self, _: &Binding) -> Result<Option<String>> {
		Ok(self.stamp.clone())
	}
}

#[derive(Clone)]
struct NativeFixture {
	fault: &'static str,
	binding: Binding,
	context: aidash_domain::semantic::remote::NativeContext,
	ordinary: aidash_domain::semantic::results::Match,
	recorded: Arc<Mutex<Vec<aidash_domain::semantic::remote::NativeContext>>>,
	cycles: Arc<Mutex<Vec<i32>>>,
}
impl NativeFixture {
	fn new() -> Self {
		use aidash_domain::semantic::remote::{
			NativeBank, NativeBinding, NativeContext, NativeRecall, NativeRequest,
		};
		let bank = aidash_domain::memory::Bank {
			home: "aidash://home".into(),
			tenant: "tenant".into(),
			thread: task().thread_id,
			participant: Some(Uuid::from_u128(100)),
		};
		let mut bound = binding();
		let Binding::RequiredHome {
			native, embedding, ..
		} = &mut bound
		else {
			unreachable!()
		};
		let mut provider = (**embedding).clone();
		provider.entry.id = "memory".into();
		*native = Some(Box::new(NativeBinding {
			selection: NativeRequest {
				participant: bank.participant.unwrap(),
				expected_revision: 1,
				provider: provider.entry.clone(),
			},
			generation: None,
			participant: aidash_domain::memory::Binding {
				bank: bank.clone(),
				participant_revision: 1,
				agent: provider.entry.clone(),
				provider: provider.entry.clone(),
			},
			agent: provider.clone(),
			banks: vec![NativeBank {
				bank: bank.clone(),
				provider: provider.clone(),
				roles: vec![],
				max_context_tokens: 8192,
				cache_max_age_seconds: 60,
				cache_max_attempts: 2,
			}],
		}));
		let units = (0..2).map(|index| serde_json::from_value(json!({
			"id":Uuid::from_u128(110+index),"bank":bank,"revision":1,
			"content":{"text":"Delivered native quotation / 記憶 ".repeat(16),"kind":"world","learning":"fact","verification":"unverified","mental_model":null,"occurred":null,"entities":[],"evidence":[],"links":[]},
			"learned_at":Utc.timestamp_opt(0,0).unwrap(),"updated_at":Utc.timestamp_opt(0,0).unwrap(),"deleted":false,"stale":false
		})).unwrap()).collect();
		Self {
			fault: "",
			binding: bound,
			context: NativeContext {
				banks: vec![NativeRecall {
					bank,
					provider: provider.entry,
					recall: aidash_domain::memory::Recall::Ready { units },
				}],
			},
			ordinary: aidash_domain::semantic::results::Match {
				entry_id: Uuid::from_u128(90),
				revision: 1,
				source: json!({"kind":"memory"}),
				agent: None,
				metadata: json!({}),
				text: "Ordinary source retained with its exact proof".into(),
				score: 0.75,
			},
			recorded: Default::default(),
			cycles: Default::default(),
		}
	}
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn native_dependencies_follow_final_budget_fitting_and_failed_receipts_record_nothing(
	#[case] fail: bool,
) {
	let mut native = NativeFixture::new();
	if fail {
		native.context.banks[0].recall = aidash_domain::memory::Recall::NoSpace;
	}
	let mut reference = cached_receipt("candidate");
	reference.binding = native.binding.clone();
	reference.memory = Some(native.context.clone());
	reference.result.matches = vec![native.ordinary.clone()];
	reference.fit_budget(100_000).unwrap();
	let mut op = operation();
	op.max_tokens = reference.estimated_tokens - 1;
	let mut repo = Repository::new();
	repo.native = Some(native.clone());
	repo.journal.native = Some(native.clone());
	{
		let mut record = repo.journal.record.lock().unwrap();
		record.digest = op.digest().unwrap();
		record.binding = json!({"operation":op,"semantic":native.binding});
	}
	let result = run_search(&repo, "aidash://receiver", op).await;
	let recorded = native.recorded.lock().unwrap();
	if fail {
		assert!(matches!(
			result,
			Err(Error::RemoteSemantic(Failure::ContextBudget))
		));
		assert!(
			recorded.is_empty(),
			"failed receipts create no native dependencies"
		);
	} else {
		let receipt = result.unwrap();
		let context = receipt.memory.unwrap();
		let aidash_domain::memory::Recall::Ready { units } = &context.banks[0].recall else {
			panic!("one native unit fits")
		};
		assert_eq!(units.len(), 1);
		assert_eq!(receipt.result.matches.len(), 1);
		assert_eq!(
			*recorded,
			vec![context],
			"journal records only the exact delivered native context"
		);
	}
}
#[rstest]
#[case("attempt")]
#[case("commit")]
#[tokio::test]
async fn native_finalization_failures_rollback_dependencies_and_receipt(
	#[case] fault: &'static str,
) {
	let mut native = NativeFixture::new();
	native.fault = fault;
	let mut op = operation();
	op.max_tokens = 16_384;
	let mut repo = Repository::new();
	repo.native = Some(native.clone());
	repo.journal.native = Some(native.clone());
	{
		let mut record = repo.journal.record.lock().unwrap();
		record.digest = op.digest().unwrap();
		record.binding = json!({"operation":op,"semantic":native.binding});
	}
	let result = run_search(&repo, "aidash://receiver", op).await;
	assert!(
		matches!(result, Err(Error::RemoteSemantic(Failure::Unavailable))),
		"{result:?}"
	);
	assert!(
		native.recorded.lock().unwrap().is_empty(),
		"abandoned native dependencies must roll back"
	);
	let record = repo.journal.record.lock().unwrap();
	assert!(record.receipt.is_none());
	assert_eq!(record.state, "WAITING");
}

/// A native memory model attempt still inside its call deadline leaves the
/// operation waiting as `Pending`. It neither pauses the operation nor spends
/// one of its outage retries, however long the call deadline is (#233). Each
/// fresh claim repeats the charged thread embedding, so a repeated wait
/// backs off to `PENDING_REPLAY_SECONDS`.
/// A resume keeps the remote operation ID but opens a new journal cycle; the
/// Home's native memory ledger counts its retries in that cycle (#291).
#[rstest]
#[tokio::test]
async fn native_memory_runs_in_the_claimed_journal_cycle() {
	// Arrange
	let mut native = NativeFixture::new();
	native.fault = "pending";
	let mut op = operation();
	op.max_tokens = 16_384;
	let mut repo = Repository::new();
	repo.native = Some(native.clone());
	repo.journal.native = Some(native.clone());
	{
		let mut record = repo.journal.record.lock().unwrap();
		record.digest = op.digest().unwrap();
		record.binding = json!({"operation":op,"semantic":native.binding});
		record.cycle = 2;
	}
	// Act
	let _ = run_search(&repo, "aidash://receiver", op).await;
	// Assert
	assert_eq!(*native.cycles.lock().unwrap(), vec![2]);
}

#[rstest]
#[case(None, 1)]
#[case(Some("pending"), aidash_domain::semantic::PENDING_REPLAY_SECONDS)]
#[tokio::test]
async fn a_live_native_memory_attempt_waits_without_spending_an_outage_retry(
	#[case] previous: Option<&str>,
	#[case] seconds: i64,
) {
	// Arrange
	let mut native = NativeFixture::new();
	native.fault = "pending";
	let mut op = operation();
	op.max_tokens = 16_384;
	let mut repo = Repository::new();
	repo.native = Some(native.clone());
	repo.journal.native = Some(native.clone());
	{
		let mut record = repo.journal.record.lock().unwrap();
		record.digest = op.digest().unwrap();
		record.binding = json!({"operation":op,"semantic":native.binding});
		record.error = previous.map(str::to_owned);
	}
	// Act
	let result = run_search(&repo, "aidash://receiver", op).await;
	// Assert
	assert!(
		matches!(result, Err(Error::RemoteSemantic(Failure::Pending))),
		"{result:?}"
	);
	let record = repo.journal.record.lock().unwrap();
	assert_eq!(record.state, "WAITING");
	assert_eq!(record.failures, 0, "a live attempt spends no outage retry");
	assert_eq!(record.error.as_deref(), Some("pending"));
	assert_eq!(
		record.next_attempt,
		Some(Utc.timestamp_opt(seconds, 0).unwrap()),
		"the operation is claimable again after {seconds} s"
	);
}

#[rstest]
#[case("disabled")]
#[case("binding")]
#[case("admission")]
#[case("revision")]
#[case("input")]
#[case("query")]
#[case("retired_query_order")]
#[case("input_digest")]
#[case("receiver")]
#[tokio::test]
async fn current_authority_and_complete_input_boundary_precede_journal_or_provider_effects(
	#[case] denied: &'static str,
) {
	let mut repo = Repository::new();
	repo.denied = Some(denied);
	let mut op = operation();
	if denied == "query" {
		op.query = "forged query".into();
	} else if denied == "retired_query_order" {
		op.query = "title\nintent\ninput text".into();
	} else if denied == "input_digest" {
		op.boundary.inputs_digest = "forged inputs".into();
	}
	let result = run_search(&repo, "aidash://receiver", op).await;
	if matches!(denied, "disabled" | "input") {
		assert!(matches!(result, Err(Error::RemoteSemantic(_))));
	} else {
		assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
	}
	assert_eq!(repo.authority.lock().unwrap().active, 0);
	let trace = repo.trace.lock().unwrap();
	assert!(!trace.contains(&"journal"));
	assert!(!trace.contains(&"claim"));
	assert!(trace.contains(&"finish_denied"));
	if denied != "receiver" {
		assert!(!trace.contains(&"receiver"));
	}
}
#[rstest]
#[tokio::test]
async fn an_index_reconfigured_to_a_tenant_embedding_keeps_the_same_authority_path() {
	// ADR 0006: the Home embeds Tenant-backed queries itself, so a Tenant
	// embedding follows exactly the authority and journal steps of any other.
	let mut repo = Repository::new();
	repo.tenant_embedding = true;
	let receipt = run_search(&repo, "aidash://receiver", operation())
		.await
		.unwrap();
	assert_eq!(receipt.operation_id, operation().id);
	assert_eq!(repo.authority.lock().unwrap().active, 0);
	let trace = repo.trace.lock().unwrap();
	assert!(trace.contains(&"candidates"));
	assert!(trace.contains(&"claim"));
	assert!(!trace.contains(&"finish_denied"));
}
#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn invalid_operation_or_wrong_home_is_rejected_before_any_source_lease(
	#[case] malformed: bool,
) {
	let repo = Repository::new();
	let mut op = operation();
	if malformed {
		op.max_tokens = 0;
	} else {
		op.home_node = "aidash://other".into();
	}
	assert!(run_search(&repo, "aidash://receiver", op).await.is_err());
	assert!(repo.trace.lock().unwrap().is_empty());
	assert_eq!(repo.authority.lock().unwrap().opened, 0);
}
#[rstest]
#[tokio::test]
async fn empty_candidates_complete_one_attempt_without_provider_effects_and_reacquire_authority() {
	let repo = Repository::new();
	let receipt = run_search(&repo, "aidash://receiver", operation())
		.await
		.unwrap();
	assert_eq!(receipt.operation_id, operation().id);
	assert_eq!(receipt.operation_digest, operation().digest().unwrap());
	assert!(receipt.result.matches.is_empty());
	assert!(receipt.sources.is_empty());
	assert_eq!(repo.authority.lock().unwrap().active, 0);
	assert_eq!(repo.authority.lock().unwrap().opened, 3);
	assert_eq!(
		*repo.trace.lock().unwrap(),
		vec![
			"description",
			"binding",
			"worker",
			"receiver",
			// Read before the candidates and recorded with the receipt: a corpus
			// change in between leaves an older digest, so reuse fails closed.
			"corpus",
			"candidates",
			// The Read lease ends before the first journal write (ADR 0234).
			"finish_ok",
			"drop_lease",
			"journal",
			"journal",
			"claim",
			// An empty answer is saved only for candidates that are still current.
			"description",
			"binding",
			"worker",
			"candidates",
			"finish_ok",
			"drop_lease",
			"journal",
			"complete",
			"description",
			"finish_ok",
			"drop_lease"
		]
	);
}
#[rstest]
#[tokio::test]
async fn cached_receipt_replays_only_when_current_candidate_identity_still_matches() {
	let repo = Repository::new();
	repo.cached(&digest(&json!([])));
	let receipt = run_search(&repo, "aidash://receiver", operation())
		.await
		.unwrap();
	assert_eq!(receipt.retrieved_at, Utc.timestamp_opt(0, 0).unwrap());
	assert_eq!(repo.authority.lock().unwrap().opened, 2);
	let trace = repo.trace.lock().unwrap();
	assert!(!trace.contains(&"claim"));
	assert!(!trace.contains(&"complete"));
	assert!(!trace.contains(&"expire_cache"));
}
#[rstest]
#[tokio::test]
async fn changed_candidate_set_expires_cached_receipt_before_claiming_a_new_attempt() {
	let repo = Repository::new();
	repo.cached("different candidates");
	let receipt = run_search(&repo, "aidash://receiver", operation())
		.await
		.unwrap();
	assert_eq!(receipt.candidate_digest, digest(&json!([])));
	let trace = repo.trace.lock().unwrap();
	let expiry = trace.iter().position(|v| *v == "expire_cache").unwrap();
	let claim = trace.iter().position(|v| *v == "claim").unwrap();
	assert!(expiry < claim);
	assert!(trace.contains(&"complete"));
}
/// Native memory changed after this search read it. Its reading is the stale one,
/// so it neither expires the receipt of a newer search nor saves its own answer.
#[rstest]
#[case::cached(true)]
#[case::empty(false)]
#[tokio::test]
async fn an_outdated_reading_neither_expires_a_receipt_nor_saves_one(#[case] cached: bool) {
	let mut repo = Repository::new();
	repo.memory_changes = true;
	if cached {
		repo.cached("newer candidates");
	}
	assert!(matches!(
		run_search(&repo, "aidash://receiver", operation()).await,
		Err(Error::RemoteSemantic(Failure::Unavailable))
	));
	let trace = repo.trace.lock().unwrap();
	assert!(!trace.contains(&"expire_cache"));
	assert!(!trace.contains(&"complete"));
	assert_eq!(trace.contains(&"claim"), !cached);
	let record = repo.journal.record.lock().unwrap();
	assert_eq!(record.state, if cached { "READY" } else { "WAITING" });
	assert_eq!(record.receipt.is_some(), cached);
}
#[rstest]
#[tokio::test]
async fn expiring_a_stale_receipt_keeps_the_one_another_search_stored_since() {
	let repo = Repository::new();
	repo.cached("different candidates");
	*repo.journal.superseded_by.lock().unwrap() = Some(cached_receipt(&digest(&json!([]))));
	let receipt = run_search(&repo, "aidash://receiver", operation())
		.await
		.unwrap();
	assert_eq!(receipt.candidate_digest, digest(&json!([])));
	let trace = repo.trace.lock().unwrap();
	assert!(trace.contains(&"expire_cache"));
	assert!(
		!trace.contains(&"claim"),
		"the newer receipt answers without a second paid search"
	);
}
#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test]
async fn queued_revocation_is_observed_after_release_before_cached_or_new_receipt_delivery(
	#[case] cached: bool,
) {
	let mut repo = Repository::new();
	// A new empty answer is confirmed in a lease of its own before it is saved.
	repo.revoked_after = Some(if cached { 1 } else { 2 });
	if cached {
		repo.cached(&digest(&json!([])));
	}
	assert!(matches!(
		run_search(&repo, "aidash://receiver", operation()).await,
		Err(Error::ForbiddenBecause(
			ForbiddenReason::CrossNodeGrantRevoked
		))
	));
	assert_eq!(repo.authority.lock().unwrap().active, 0);
	let trace = repo.trace.lock().unwrap();
	assert_eq!(
		&trace[trace.len() - 2..],
		[if cached { "journal" } else { "complete" }, "description"]
	);
}
#[rstest]
#[tokio::test]
async fn cancelling_receiver_verification_drops_the_original_credential_scope() {
	let mut repo = Repository::new();
	repo.blocked = true;
	let mut pending = Box::pin(run_search(&repo, "aidash://receiver", operation()));
	assert!(futures_util::poll!(&mut pending).is_pending());
	assert_eq!(repo.authority.lock().unwrap().active, 1);
	drop(pending);
	assert_eq!(repo.authority.lock().unwrap().active, 0);
	let trace = repo.trace.lock().unwrap();
	assert_eq!(trace.last(), Some(&"drop_lease"));
	assert!(!trace.contains(&"journal"));
}
