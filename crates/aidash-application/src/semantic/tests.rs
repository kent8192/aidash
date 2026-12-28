use super::*;
use crate::ports::VectorIndex;
use aidash_domain::ForbiddenReason;
use aidash_domain::semantic::{
	EmbeddingConfig, Point, Source, VectorConfig, VectorFilter,
	indexing::{IndexingEntry, IndexingPlan},
};
use async_trait::async_trait;
use rstest::rstest;
use std::{
	collections::BTreeSet,
	sync::{Arc, Mutex},
};

#[derive(Clone)]
struct Fixture(Arc<Mutex<State>>);
struct State {
	trace: Vec<String>,
	faults: BTreeSet<String>,
	restore_denial: Option<&'static str>,
	exists: bool,
	locked: bool,
	thread_denied: bool,
	write: bool,
	read: bool,
	authority: Value,
	current: Value,
	text: Option<String>,
	plan: IndexingPlan,
	entry: IndexingEntry,
	old: Option<(Option<String>, bool)>,
	present: bool,
	pending_embed: bool,
	payload: Option<Value>,
	next_point: Option<Uuid>,
	retry: Option<(i32, f64)>,
	points: Vec<Uuid>,
	collections: Vec<String>,
	cleanup_locked: bool,
	cleanup_failure: Vec<Option<String>>,
	description: Option<String>,
	embedded_text: Option<String>,
	/// Another indexer took the entry while its embedding was under way.
	claim_lost: bool,
	/// The indexer's write permission is revoked during the embedding call.
	revoke_during_call: bool,
	/// New descriptions the image gets while its bytes are read, last first.
	described_during_reads: Vec<String>,
	/// The image's bytes are not in the store.
	image_missing: bool,
}
fn vector_config() -> VectorConfig {
	VectorConfig {
		provider: "postgres".into(),
		endpoint: "https://fixture.invalid".into(),
		credential_env: None,
	}
}
impl Default for Fixture {
	fn default() -> Self {
		let authority = json!({"credential":"current", "subjects":["user","agent"]});
		Self(Arc::new(Mutex::new(State {
			trace: vec![],
			faults: BTreeSet::new(),
			restore_denial: None,
			exists: true,
			locked: true,
			thread_denied: false,
			write: true,
			read: true,
			current: authority.clone(),
			authority,
			text: Some("source text".into()),
			plan: IndexingPlan {
				collection: "physical_collection".into(),
				tenant: "tenant".into(),
				revision: 7,
				spec: json!({"embedding":{"provider":"openai_compatible","endpoint":"https://fixture.invalid","model":"approved","model_version":"1","dimensions":3},"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":true,"max_sources":32,"max_results":10,"max_result_tokens":1024,"max_input_bytes":4096}),
			},
			entry: IndexingEntry {
				id: Uuid::from_u128(1),
				thread_id: Uuid::from_u128(2),
				source: json!({"kind":"memory","text":"source text"}),
				revision: 3,
				point_id: Uuid::from_u128(4),
				state: aidash_domain::semantic::indexing::EntryState::Pending,
				attempts: 0,
			},
			old: None,
			present: false,
			pending_embed: false,
			payload: None,
			next_point: None,
			retry: None,
			points: vec![],
			collections: vec![],
			cleanup_locked: true,
			cleanup_failure: vec![],
			description: None,
			embedded_text: None,
			claim_lost: false,
			revoke_during_call: false,
			described_during_reads: vec![],
			image_missing: false,
		})))
	}
}
impl Fixture {
	fn record(&self, action: &str) -> Result<()> {
		let mut state = self.0.lock().unwrap();
		state.trace.push(action.into());
		if state.faults.contains(action) {
			Err(Error::Internal(format!("fault:{action}")))
		} else {
			Ok(())
		}
	}
	fn trace(&self) -> Vec<String> {
		self.0.lock().unwrap().trace.clone()
	}
	fn fault(&self, action: &str) {
		self.0.lock().unwrap().faults.insert(action.into());
	}
	fn id(&self) -> Uuid {
		self.0.lock().unwrap().entry.id
	}
	fn has(&self, action: &str) -> bool {
		self.trace().iter().any(|actual| actual == action)
	}
}
/// The image every attachment source of the fixture names.
const INDEXED_IMAGE: &[u8] = b"\x89PNG\r\n\x1a\n";

struct Visibility(Fixture);
#[async_trait]
impl SemanticVisibility for Visibility {}
impl Drop for Visibility {
	fn drop(&mut self) {
		self.0
			.0
			.lock()
			.unwrap()
			.trace
			.push("visibility_drop".into());
	}
}
struct Session {
	fixture: Fixture,
	closed: bool,
}
impl Drop for Session {
	fn drop(&mut self) {
		if !self.closed {
			self.fixture
				.0
				.lock()
				.unwrap()
				.trace
				.push("rollback_drop".into());
		}
	}
}
struct Cleanup {
	fixture: Fixture,
	closed: bool,
}
impl Drop for Cleanup {
	fn drop(&mut self) {
		if !self.closed {
			self.fixture
				.0
				.lock()
				.unwrap()
				.trace
				.push("cleanup_rollback".into());
		}
	}
}

#[async_trait]
impl SemanticIndexingRepository for Fixture {
	async fn begin_visibility(
		&self,
		_outside: &mut crate::OutsideTx,
	) -> Result<Box<dyn SemanticVisibility>> {
		self.record("visibility")?;
		Ok(Box::new(Visibility(self.clone())))
	}
	async fn due(&self, _outside: &mut crate::OutsideTx) -> Result<Vec<Uuid>> {
		self.record("due")?;
		Ok(vec![self.id()])
	}
	async fn initial(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
	) -> Result<Option<(Uuid, Value)>> {
		self.record("initial")?;
		let s = self.0.lock().unwrap();
		Ok(s.exists.then(|| (s.entry.thread_id, s.authority.clone())))
	}
	fn with_restore<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		_: Uuid,
		_: &Value,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn SemanticIndexingSession,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.record("restore")?;
			{
				let mut s = self.0.lock().unwrap();
				if s.revoke_during_call && s.trace.iter().any(|item| item == "embed") {
					s.write = false;
				}
				match s.restore_denial {
					Some("forbidden") => {
						return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
					}
					Some("unauthorized") => return Err(Error::Unauthorized),
					Some("missing") => return Err(Error::NotFound("identity".into())),
					_ => {}
				}
			}
			let mut session = Session {
				fixture: self.clone(),
				closed: false,
			};
			let result = work(&mut session, std::marker::PhantomData).await;
			session.closed = true;
			self.record(if result.is_ok() { "commit" } else { "rollback" })?;
			result
		})
	}
	async fn revoke(
		&self,
		_outside: &mut crate::OutsideTx,
		_: Uuid,
		_: Uuid,
		authority: &Value,
	) -> Result<()> {
		assert_eq!(*authority, self.0.lock().unwrap().authority);
		self.record("revoke_authority")
	}
	async fn read_image(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &PlannedImage,
	) -> Result<Vec<u8>> {
		self.record("read_image")?;
		let mut state = self.0.lock().unwrap();
		if let Some(description) = state.described_during_reads.pop() {
			state.description = Some(description);
		}
		if state.image_missing {
			return Err(Error::NotFound("attachment unavailable".into()));
		}
		Ok(INDEXED_IMAGE.to_vec())
	}
	async fn cleanup_due(&self, _outside: &mut crate::OutsideTx) -> Result<CleanupBatch> {
		self.record("cleanup_due")?;
		let s = self.0.lock().unwrap();
		Ok(CleanupBatch {
			points: s.points.clone(),
			collections: s.collections.clone(),
		})
	}
	fn with_cleanup<'o>(
		&'o self,
		_outside: &'o mut crate::OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn SemanticCleanupSession,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.record("cleanup_begin")?;
			let mut cleanup = Cleanup {
				fixture: self.clone(),
				closed: false,
			};
			let result = work(&mut cleanup, std::marker::PhantomData).await;
			if result.is_ok() {
				self.record("cleanup_commit")?;
				cleanup.closed = true;
			}
			result
		})
	}
}
#[async_trait]
impl SemanticIndexingSession for Session {
	fn durable(&mut self) {
		self.fixture.record("durable").unwrap();
	}
	async fn thread_write(&mut self, _: Uuid) -> Result<()> {
		self.fixture.record("thread")?;
		if self.fixture.0.lock().unwrap().thread_denied {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	async fn plan(&mut self, _: Uuid) -> Result<IndexingPlan> {
		self.fixture.record("plan")?;
		Ok(self.fixture.0.lock().unwrap().plan.clone())
	}
	async fn lock_entry(&mut self, _: Uuid) -> Result<Option<IndexingEntry>> {
		self.fixture.record("entry")?;
		let s = self.fixture.0.lock().unwrap();
		Ok(s.locked.then(|| s.entry.clone()))
	}
	async fn authority(&mut self, _: Uuid) -> Result<Value> {
		self.fixture.record("authority")?;
		Ok(self.fixture.0.lock().unwrap().current.clone())
	}
	async fn permits(&mut self, action: &str) -> Result<bool> {
		self.fixture.record(action)?;
		let s = self.fixture.0.lock().unwrap();
		Ok(if action == "semantic.write" {
			s.write
		} else {
			s.read
		})
	}
	async fn source(&mut self, _: Uuid, _: &Source) -> Result<Option<String>> {
		self.fixture.record("source")?;
		Ok(self.fixture.0.lock().unwrap().text.clone())
	}
	async fn image(&mut self, _: Uuid, _: &Source, max: usize) -> Result<Option<IndexImageRead>> {
		self.fixture.record("image")?;
		Ok(Some(if INDEXED_IMAGE.len() > max {
			IndexImageRead::TooLarge
		} else {
			IndexImageRead::Planned(PlannedImage {
				media_type: "image/png".into(),
				description: self.fixture.0.lock().unwrap().description.clone(),
				sha256: indexing::content_digest_bytes(INDEXED_IMAGE),
				size: INDEXED_IMAGE.len() as i64,
				bytes: ImageBytes::Object {
					tenant: "acme".into(),
					id: Uuid::from_u128(30),
				},
			})
		}))
	}
	async fn unsupported(
		&mut self,
		_: Uuid,
		reason: aidash_domain::semantic::indexing::UnsupportedReason,
	) -> Result<()> {
		self.fixture
			.record(&format!("unsupported:{}", reason.as_str()))
	}
	async fn prepare_embed_image(
		&mut self,
		_: Uuid,
		_: &EmbeddingConfig,
		image: &IndexImage,
		_: Uuid,
	) -> Result<Box<dyn crate::ports::semantic::embedding::PendingEmbedding>> {
		self.fixture.record("embed_image")?;
		if let aidash_domain::semantic::EmbeddingInput::DescribedImage { text, .. } = image.input()
		{
			self.fixture.0.lock().unwrap().embedded_text = Some(text.to_owned());
		}
		Ok(Box::new(crate::ports::semantic::embedding::Ready(Ok(
			vec![0.1, 0.2, 0.3],
		))))
	}
	async fn set_revoked(&mut self, _: Uuid, reason: &str) -> Result<()> {
		self.fixture.record(&format!("revoked:{reason}"))
	}
	async fn retire_points(&mut self, _: Uuid) -> Result<()> {
		self.fixture.record("retire")
	}
	async fn history(&mut self, _: Uuid, _: Uuid, _: i64, state: &str, _: &str) -> Result<()> {
		self.fixture.record(&format!("history:{state}"))
	}
	async fn point(&mut self, _: Uuid) -> Result<Option<(Option<String>, bool)>> {
		self.fixture.record("point")?;
		Ok(self.fixture.0.lock().unwrap().old.clone())
	}
	async fn defer(&mut self, _: Uuid) -> Result<()> {
		self.fixture.record("defer")
	}
	async fn claim(&mut self, _: Uuid, seconds: i64) -> Result<String> {
		assert_eq!(seconds, INDEX_CLAIM_SECONDS);
		self.fixture.record("claim")?;
		Ok("claim".into())
	}
	async fn reclaim(&mut self, id: Uuid, claim: &str) -> Result<Option<IndexingEntry>> {
		assert_eq!(claim, "claim");
		if self.fixture.0.lock().unwrap().claim_lost {
			self.fixture.record("claim_lost")?;
			return Ok(None);
		}
		self.lock_entry(id).await
	}
	async fn rotate(&mut self, _: Uuid, point: Uuid) -> Result<IndexingEntry> {
		self.fixture.record("rotate")?;
		let mut s = self.fixture.0.lock().unwrap();
		s.next_point = Some(point);
		s.entry.point_id = point;
		s.entry.revision += 1;
		s.entry.state = aidash_domain::semantic::indexing::EntryState::Pending;
		Ok(s.entry.clone())
	}
	async fn schedule_point(&mut self, _: &str) -> Result<()> {
		self.fixture.record("schedule")
	}
	async fn prepare_embed(
		&mut self,
		_: Uuid,
		config: &EmbeddingConfig,
		_: &str,
		_: Uuid,
	) -> Result<Box<dyn crate::ports::semantic::embedding::PendingEmbedding>> {
		assert_eq!(config.dimensions, 3);
		self.fixture.record("embed")?;
		let pending = self.fixture.0.lock().unwrap().pending_embed;
		Ok(Box::new(Embedding { pending }))
	}
	async fn record_digest(&mut self, _: Uuid, digest: &str) -> Result<()> {
		let (source, description) = {
			let state = self.fixture.0.lock().unwrap();
			(state.entry.source.clone(), state.description.clone())
		};
		let expected = if source["kind"] == "working_image" || source["kind"] == "attachment_image"
		{
			indexing::image_digest(
				&indexing::content_digest_bytes(INDEXED_IMAGE),
				description.as_deref(),
			)
		} else {
			indexing::content_digest("source text")
		};
		assert_eq!(digest, expected);
		self.fixture.record("digest")
	}
	async fn ready(&mut self, _: Uuid) -> Result<()> {
		self.fixture.record("ready")
	}
	async fn failed(
		&mut self,
		_: Uuid,
		failure: aidash_domain::semantic::indexing::IndexFailure,
	) -> Result<()> {
		self.fixture.record("failed")?;
		match failure {
			aidash_domain::semantic::indexing::IndexFailure::Retry { attempts, delay } => {
				self.fixture.0.lock().unwrap().retry = Some((attempts, delay))
			}
			aidash_domain::semantic::indexing::IndexFailure::Failed { .. } => {
				self.fixture.record("exhausted")?
			}
		}
		Ok(())
	}
}
#[async_trait]
impl SemanticCleanupSession for Cleanup {
	async fn lock_point(&mut self, _: Uuid) -> Result<Option<(String, VectorConfig)>> {
		self.fixture.record("lock_point")?;
		Ok(self
			.fixture
			.0
			.lock()
			.unwrap()
			.cleanup_locked
			.then(|| ("physical_collection".into(), vector_config())))
	}
	async fn lock_collection(&mut self, _: &str) -> Result<Option<VectorConfig>> {
		self.fixture.record("lock_collection")?;
		Ok(self
			.fixture
			.0
			.lock()
			.unwrap()
			.cleanup_locked
			.then(vector_config))
	}
	async fn record_point(&mut self, _: Uuid, failure: Option<&str>) -> Result<()> {
		self.fixture.record("record_point")?;
		self.fixture
			.0
			.lock()
			.unwrap()
			.cleanup_failure
			.push(failure.map(str::to_owned));
		Ok(())
	}
	async fn record_collection(&mut self, _: &str, failure: Option<&str>) -> Result<()> {
		self.fixture.record("record_collection")?;
		self.fixture
			.0
			.lock()
			.unwrap()
			.cleanup_failure
			.push(failure.map(str::to_owned));
		Ok(())
	}
}
#[async_trait]
impl VectorIndex for Fixture {
	async fn ensure_collection(
		&self,
		_: &VectorConfig,
		collection: &str,
		dimensions: usize,
	) -> Result<()> {
		assert_eq!(collection, "physical_collection");
		assert_eq!(dimensions, 3);
		self.record("ensure")
	}
	async fn upsert(
		&self,
		_: &VectorConfig,
		collection: &str,
		point: Uuid,
		vector: &[f32],
		payload: Value,
	) -> Result<()> {
		assert_eq!(collection, "physical_collection");
		assert_eq!(point, self.0.lock().unwrap().entry.point_id);
		assert_eq!(vector, [0.1, 0.2, 0.3]);
		self.record("upsert")?;
		self.0.lock().unwrap().payload = Some(payload);
		Ok(())
	}
	async fn delete_point(&self, _: &VectorConfig, _: &str, _: Uuid) -> Result<()> {
		self.record("delete_point")
	}
	async fn delete_collection(&self, _: &VectorConfig, _: &str) -> Result<()> {
		self.record("delete_collection")
	}
	async fn query(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &VectorConfig,
		_: &str,
		_: &[f32],
		_: VectorFilter<'_>,
		_: usize,
	) -> Result<Vec<Point>> {
		panic!("indexing cannot query candidates")
	}
	async fn present(
		&self,
		_outside: &mut crate::OutsideTx,
		_: &VectorConfig,
		_: &str,
		_: &str,
		_: &[Uuid],
	) -> Result<bool> {
		self.record("present")?;
		Ok(self.0.lock().unwrap().present)
	}
}

async fn run_process(f: &Fixture, id: Uuid) -> Result<bool> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| process(outside, f, f, id).await,
	))
	.await
}

async fn run_sweep(f: &Fixture) -> Result<usize> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| sweep(outside, f, f).await,
	))
	.await
}

#[rstest]
#[tokio::test]
async fn indexing_uses_both_permissions_and_commits_ready_after_external_acknowledgement() {
	let f = Fixture::default();
	let (id, thread) = {
		let s = f.0.lock().unwrap();
		(s.entry.id, s.entry.thread_id)
	};
	assert!(run_process(&f, id).await.unwrap());
	assert_eq!(
		f.trace(),
		[
			"initial",
			"restore",
			"durable",
			"thread",
			"plan",
			"entry",
			"authority",
			"semantic.write",
			"semantic.read",
			"source",
			"point",
			"ensure",
			"embed",
			// ADR 0234: claimed and committed before the embedding call runs
			// outside both database transactions, then reopened in a fresh scope.
			"claim",
			"commit",
			"restore",
			"durable",
			"plan",
			"entry",
			"authority",
			"thread",
			"semantic.write",
			"semantic.read",
			"upsert",
			"digest",
			"ready",
			"history:READY",
			"commit"
		]
	);
	assert_eq!(
		f.0.lock().unwrap().payload,
		Some(
			json!({"entry_id":id,"revision":3,"index_revision":7,"thread_id":thread,"tenant":"tenant"})
		)
	);
}
#[rstest]
#[case::forbidden("forbidden")]
#[case::unauthorized("unauthorized")]
#[case::missing("missing")]
#[tokio::test]
async fn revoked_saved_authority_retires_only_the_exact_persisted_authority(
	#[case] denial: &'static str,
) {
	let f = Fixture::default();
	f.0.lock().unwrap().restore_denial = Some(denial);
	assert!(run_process(&f, f.id()).await.unwrap());
	assert_eq!(f.trace(), ["initial", "restore", "revoke_authority"]);
}
#[rstest]
#[case::initial("initial")]
#[case::restore("restore")]
#[case::thread("thread")]
#[case::plan("plan")]
#[case::entry("entry")]
#[case::authority("authority")]
#[case::write("semantic.write")]
#[case::read("semantic.read")]
#[case::source("source")]
#[case::point("point")]
#[case::digest("digest")]
#[case::ready("ready")]
#[case::history("history:READY")]
#[case::commit("commit")]
#[tokio::test]
async fn repository_failures_keep_the_original_failure_and_do_not_schedule_a_provider_retry(
	#[case] action: &str,
) {
	let f = Fixture::default();
	f.fault(action);
	assert!(
		matches!(run_process(&f, f.id()).await,Err(Error::Internal(message)) if message==format!("fault:{action}"))
	);
	assert!(!f.has("failed"));
	assert!(!f.has("revoke_authority"));
}
#[rstest]
#[case::deleted(false, true, false)]
#[case::skip_locked(true, false, false)]
#[case::authority_changed(true, true, true)]
#[tokio::test]
async fn deleted_busy_or_rebound_entries_are_not_indexed(
	#[case] exists: bool,
	#[case] locked: bool,
	#[case] changed: bool,
) {
	let f = Fixture::default();
	{
		let mut s = f.0.lock().unwrap();
		s.exists = exists;
		s.locked = locked;
		if changed {
			s.current = json!({"changed":true});
		}
	}
	assert!(!run_process(&f, f.id()).await.unwrap());
	assert!(!f.has("source"));
	assert!(!f.has("embed"));
	assert!(!f.has("revoked:source authority revoked or source removed"));
}
#[rstest]
#[case::thread("thread")]
#[case::write("write")]
#[case::read("read")]
#[case::source("source")]
#[case::disabled("disabled")]
#[tokio::test]
async fn unavailable_authority_source_or_index_retires_vectors_without_external_effects(
	#[case] reason: &str,
) {
	let f = Fixture::default();
	{
		let mut s = f.0.lock().unwrap();
		match reason {
			"thread" => s.thread_denied = true,
			"write" => s.write = false,
			"read" => s.read = false,
			"source" => s.text = None,
			"disabled" => s.plan.spec["enabled"] = json!(false),
			_ => panic!("unknown fixture"),
		}
	}
	assert!(run_process(&f, f.id()).await.unwrap());
	assert!(f.has("retire"));
	assert!(f.has("history:REVOKED"));
	assert!(f.has("commit"));
	assert!(!f.has("embed"));
	assert!(f.has(if reason == "disabled" {
		"revoked:semantic index disabled"
	} else {
		"revoked:source authority revoked or source removed"
	}));
	if reason == "thread" {
		assert!(!f.has("semantic.write"));
	}
	if reason == "write" {
		assert!(!f.has("semantic.read"));
	}
}
#[rstest]
#[tokio::test]
async fn repeated_revocation_keeps_tombstones_without_duplicate_history() {
	let f = Fixture::default();
	{
		let mut s = f.0.lock().unwrap();
		s.text = None;
		s.entry.state = aidash_domain::semantic::indexing::EntryState::Revoked;
	}
	assert!(run_process(&f, f.id()).await.unwrap());
	assert!(f.has("retire"));
	assert!(!f.has("history:REVOKED"));
}
#[rstest]
#[tokio::test]
async fn an_acknowledged_current_point_is_deferred_without_embedding() {
	let f = Fixture::default();
	{
		let mut s = f.0.lock().unwrap();
		s.entry.state = aidash_domain::semantic::indexing::EntryState::Ready;
		s.old = Some((Some(indexing::content_digest("source text")), false));
		s.present = true;
	}
	assert!(run_process(&f, f.id()).await.unwrap());
	assert!(f.has("present"));
	assert!(f.has("defer"));
	assert!(!f.has("ensure"));
}
#[rstest]
#[case::retired(true, Some("old"))]
#[case::changed(false, Some("old"))]
#[case::retired_unwritten(true, None)]
#[tokio::test]
async fn changing_a_physical_point_commits_its_new_identity_before_external_io(
	#[case] retired: bool,
	#[case] digest: Option<&str>,
) {
	let f = Fixture::default();
	let original = f.0.lock().unwrap().entry.point_id;
	f.0.lock().unwrap().old = Some((digest.map(str::to_owned), retired));
	assert!(run_process(&f, f.id()).await.unwrap());
	let next = f.0.lock().unwrap().next_point.unwrap();
	assert_ne!(original, next);
	assert!(!next.is_nil());
	assert!(f.has("schedule"));
	assert!(f.has("history:PENDING"));
	assert!(f.has("commit"));
	assert!(!f.has("ensure"));
	assert!(!f.has("embed"));
}
#[rstest]
#[case::ensure("ensure")]
#[case::embedding("embed")]
#[case::upsert("upsert")]
#[tokio::test]
async fn uncertain_external_requests_schedule_a_durable_bounded_retry(#[case] action: &str) {
	let f = Fixture::default();
	f.fault(action);
	f.0.lock().unwrap().entry.attempts = 8;
	assert!(run_process(&f, f.id()).await.unwrap());
	assert_eq!(f.0.lock().unwrap().retry, Some((9, 256.0)));
	assert!(f.has("history:ERROR"));
	assert!(f.has("commit"));
	assert!(!f.has("ready"));
}
#[rstest]
#[tokio::test]
async fn invalid_text_is_retried_without_contacting_an_external_backend() {
	let f = Fixture::default();
	f.0.lock().unwrap().text = Some("   ".into());
	assert!(run_process(&f, f.id()).await.unwrap());
	assert_eq!(f.0.lock().unwrap().retry, Some((1, 2.0)));
	assert!(!f.has("ensure"));
}
#[rstest]
#[tokio::test]
async fn a_present_check_failure_rewrites_the_current_point_under_the_same_authority() {
	let f = Fixture::default();
	f.fault("present");
	{
		let mut s = f.0.lock().unwrap();
		s.entry.state = aidash_domain::semantic::indexing::EntryState::Ready;
		s.old = Some((Some(indexing::content_digest("source text")), false));
	}
	assert!(run_process(&f, f.id()).await.unwrap());
	assert!(f.has("upsert"));
	assert!(!f.has("rotate"));
}
#[rstest]
#[case::specification("spec")]
#[case::source("source")]
#[tokio::test]
async fn invalid_persisted_contracts_roll_back_before_provider_io(#[case] field: &str) {
	let f = Fixture::default();
	{
		let mut s = f.0.lock().unwrap();
		if field == "spec" {
			s.plan.spec["extra"] = json!(true);
		} else {
			s.entry.source = json!({"kind":"unknown"});
		}
	}
	assert!(run_process(&f, f.id()).await.is_err());
	assert!(f.has("rollback"));
	assert!(!f.has("ensure"));
}
#[rstest]
#[tokio::test]
async fn stale_authority_is_checked_before_decoding_a_changed_index_specification() {
	let f = Fixture::default();
	{
		let mut s = f.0.lock().unwrap();
		s.plan.spec = json!({"invalid":true});
		s.current = json!({"changed":true});
	}
	assert!(!run_process(&f, f.id()).await.unwrap());
	assert!(f.has("commit"));
}
#[rstest]
#[tokio::test]
async fn cancelled_embedding_rolls_back_the_restored_indexing_scope() {
	use std::{
		future::Future as _,
		task::{Context, Poll},
	};
	let f = Fixture::default();
	f.0.lock().unwrap().pending_embed = true;
	let id = f.id();
	let mut future = Box::pin(run_process(&f, id));
	let waker = futures_util::task::noop_waker();
	let mut context = Context::from_waker(&waker);
	assert!(matches!(future.as_mut().poll(&mut context), Poll::Pending));
	assert!(f.has("embed"));
	drop(future);
	assert!(f.has("commit"));
	assert!(!f.has("rollback_drop"));
	assert!(!f.has("ready"));
	assert!(!f.has("failed"));
}
#[rstest]
#[case::acknowledged(false)]
#[case::uncertain(true)]
#[tokio::test]
async fn cleanup_acknowledgements_are_recorded_under_the_same_individual_lock(
	#[case] failure: bool,
) {
	let f = Fixture::default();
	{
		let mut s = f.0.lock().unwrap();
		s.points = vec![Uuid::from_u128(9)];
		s.collections = vec!["retired".into()];
	}
	if failure {
		f.fault("delete_point");
		f.fault("delete_collection");
	}
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| cleanup(outside, &f, &f).await,
	))
	.await
	.unwrap();
	assert_eq!(
		f.trace(),
		[
			"visibility",
			"cleanup_due",
			"visibility_drop",
			"visibility",
			"cleanup_begin",
			"lock_point",
			"delete_point",
			"record_point",
			"cleanup_commit",
			"visibility_drop",
			"visibility",
			"cleanup_begin",
			"lock_collection",
			"delete_collection",
			"record_collection",
			"cleanup_commit",
			"visibility_drop"
		]
	);
	assert_eq!(
		f.0.lock().unwrap().cleanup_failure,
		if failure {
			vec![
				Some("vector deletion failed; retry scheduled".into()),
				Some("collection deletion failed; retry scheduled".into()),
			]
		} else {
			vec![None, None]
		}
	);
}
#[rstest]
#[tokio::test]
async fn skip_locked_cleanup_does_not_delete_or_acknowledge_another_workers_identity() {
	let f = Fixture::default();
	{
		let mut s = f.0.lock().unwrap();
		s.points = vec![Uuid::from_u128(9)];
		s.collections = vec!["retired".into()];
		s.cleanup_locked = false;
	}
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| cleanup(outside, &f, &f).await,
	))
	.await
	.unwrap();
	assert!(!f.has("delete_point"));
	assert!(!f.has("delete_collection"));
	assert_eq!(
		f.trace()
			.iter()
			.filter(|a| a.as_str() == "cleanup_commit")
			.count(),
		2
	);
}
#[rstest]
#[case::point_lock("lock_point")]
#[case::point_record("record_point")]
#[case::collection_lock("lock_collection")]
#[case::collection_record("record_collection")]
#[case::commit("cleanup_commit")]
#[tokio::test]
async fn cleanup_database_failures_roll_back_the_unacknowledged_tombstone(#[case] action: &str) {
	let f = Fixture::default();
	{
		let mut s = f.0.lock().unwrap();
		if action.contains("collection") {
			s.collections = vec!["retired".into()];
		} else {
			s.points = vec![Uuid::from_u128(9)];
		}
	}
	f.fault(action);
	assert!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| cleanup(outside, &f, &f).await,
		))
		.await
		.is_err()
	);
	assert!(f.has("cleanup_rollback"));
}
#[rstest]
#[tokio::test]
async fn sweep_releases_selection_visibility_and_reacquires_it_for_each_effect() {
	let f = Fixture::default();
	assert_eq!(run_sweep(&f).await.unwrap(), 1);
	let trace = f.trace();
	assert_eq!(
		&trace[..5],
		[
			"visibility",
			"due",
			"visibility_drop",
			"visibility",
			"initial"
		]
	);
	assert_eq!(
		&trace[trace.len() - 4..],
		[
			"visibility_drop",
			"visibility",
			"cleanup_due",
			"visibility_drop"
		]
	);
}

#[tokio::test]
async fn attachment_image_vector_payload_contains_only_provenance() {
	let fixture = Fixture::default();
	{
		let mut state = fixture.0.lock().unwrap();
		state.entry.source = json!({"kind":"attachment_image", "message_id": Uuid::from_u128(8), "attachment_id": Uuid::from_u128(9)});
		state.plan.spec["embedding"]["inputs"] = json!(["text", "image"]);
	}
	run_process(&fixture, fixture.id()).await.unwrap();
	assert!(
		fixture.has("embed_image"),
		"attachment image must use the image embedding input"
	);
	let payload = fixture.0.lock().unwrap().payload.clone().unwrap();
	assert_eq!(
		payload,
		json!({
			"entry_id": Uuid::from_u128(1),
			"revision": 3,
			"index_revision": 7,
			"thread_id": Uuid::from_u128(2),
			"tenant": "tenant"
		})
	);
}

#[rstest]
#[case::modality(false, 100, "modality")]
#[case::too_large(true, 1, "too_large")]
#[tokio::test]
async fn unsupported_attachment_images_do_not_call_embedding(
	#[case] image_modality: bool,
	#[case] max_image_bytes: usize,
	#[case] reason: &str,
) {
	let fixture = Fixture::default();
	{
		let mut state = fixture.0.lock().unwrap();
		state.entry.source = json!({"kind":"attachment_image", "message_id": Uuid::from_u128(8), "attachment_id": Uuid::from_u128(9)});
		state.plan.spec["embedding"]["inputs"] = if image_modality {
			json!(["text", "image"])
		} else {
			json!(["text"])
		};
		state.plan.spec["max_image_bytes"] = json!(max_image_bytes);
	}
	run_process(&fixture, fixture.id()).await.unwrap();
	assert!(fixture.has(&format!("unsupported:{reason}")));
	assert!(fixture.has("retire"));
	assert!(!fixture.has("embed_image"));
}

fn image_fixture() -> Fixture {
	let fixture = Fixture::default();
	{
		let mut state = fixture.0.lock().unwrap();
		state.entry.source = json!({"kind":"attachment_image", "message_id": Uuid::from_u128(8), "attachment_id": Uuid::from_u128(9)});
		state.plan.spec["embedding"]["inputs"] = json!(["text", "image"]);
	}
	fixture
}

#[tokio::test]
async fn an_attachment_image_is_read_after_its_scope_ended_and_checked_again() {
	let fixture = image_fixture();
	assert!(run_process(&fixture, fixture.id()).await.unwrap());
	let trace = fixture.trace();
	let at = |action: &str| trace.iter().position(|item| item == action).unwrap();
	let read = at("read_image");
	assert_eq!(trace[read - 1], "commit");
	assert_eq!(trace[read + 1], "restore");
	assert!(read < at("embed_image"));
	assert_eq!(trace.iter().filter(|item| *item == "read_image").count(), 1);
	assert_eq!(trace.iter().filter(|item| *item == "image").count(), 2);
	assert!(fixture.has("ready"));
}

#[tokio::test]
async fn an_image_described_while_it_was_read_is_embedded_with_the_new_description() {
	let fixture = image_fixture();
	fixture.0.lock().unwrap().described_during_reads = vec!["A blue bicycle".into()];
	assert!(run_process(&fixture, fixture.id()).await.unwrap());
	assert_eq!(
		fixture.0.lock().unwrap().embedded_text.as_deref(),
		Some("A blue bicycle")
	);
}

#[tokio::test]
async fn an_image_that_keeps_changing_stays_due() {
	let fixture = image_fixture();
	fixture.0.lock().unwrap().described_during_reads = (0..=IMAGE_READS)
		.map(|edit| format!("edit {edit}"))
		.collect();
	assert!(run_process(&fixture, fixture.id()).await.unwrap());
	let trace = fixture.trace();
	assert_eq!(
		trace.iter().filter(|item| *item == "read_image").count(),
		IMAGE_READS
	);
	for action in ["embed_image", "failed", "defer", "retire"] {
		assert!(!fixture.has(action), "{action}");
	}
}

#[tokio::test]
async fn an_image_whose_bytes_are_gone_is_revoked() {
	let fixture = image_fixture();
	fixture.0.lock().unwrap().image_missing = true;
	assert!(run_process(&fixture, fixture.id()).await.unwrap());
	assert!(fixture.has("revoked:source authority revoked or source removed"));
	assert!(!fixture.has("embed_image"));
}

#[rstest]
#[case::planning("image")]
#[case::reading("read_image")]
#[tokio::test]
async fn image_read_failure_is_recorded_and_does_not_abort_the_index_sweep(#[case] step: &str) {
	let fixture = image_fixture();
	fixture.fault(step);
	assert!(run_process(&fixture, fixture.id()).await.unwrap());
	assert!(fixture.has("failed"));
	assert!(!fixture.has("embed_image"));
}

#[tokio::test]
async fn an_attachment_image_is_embedded_with_its_description() {
	// Arrange
	let fixture = Fixture::default();
	{
		let mut state = fixture.0.lock().unwrap();
		state.entry.source = json!({"kind":"attachment_image", "message_id": Uuid::from_u128(8), "attachment_id": Uuid::from_u128(9)});
		state.plan.spec["embedding"]["inputs"] = json!(["text", "image"]);
		state.description = Some("A red bicycle".into());
	}

	// Act
	run_process(&fixture, fixture.id()).await.unwrap();

	// Assert
	assert!(fixture.has("embed_image"));
	assert!(fixture.has("ready"));
	assert_eq!(
		fixture.0.lock().unwrap().embedded_text.as_deref(),
		Some("A red bicycle")
	);
}

#[tokio::test]
async fn an_attachment_image_on_a_text_only_index_is_unsupported() {
	// Arrange
	let fixture = Fixture::default();
	{
		let mut state = fixture.0.lock().unwrap();
		state.entry.source = json!({"kind":"attachment_image", "message_id": Uuid::from_u128(8), "attachment_id": Uuid::from_u128(9)});
		state.description = Some("A red bicycle".into());
	}

	// Act
	run_process(&fixture, fixture.id()).await.unwrap();

	// Assert
	assert!(fixture.has("unsupported:modality"));
	assert!(!fixture.has("embed_image"));
	assert!(!fixture.has("embed"));
}

#[tokio::test]
async fn a_retired_working_image_is_never_embedded() {
	let fixture = Fixture::default();
	fixture.0.lock().unwrap().entry.source = json!({"kind":"working_image"});
	assert!(run_process(&fixture, fixture.id()).await.unwrap());
	assert!(fixture.has("retire"));
	assert!(!fixture.has("image"));
	assert!(!fixture.has("embed_image"));
}

#[tokio::test]
async fn exhausted_indexing_commits_the_failure_without_another_automatic_retry() {
	let f = Fixture::default();
	f.fault("embed");
	f.0.lock().unwrap().entry.attempts = 9;
	assert!(run_process(&f, f.id()).await.unwrap());
	assert!(f.has("exhausted") && f.has("history:ERROR") && f.has("commit"));
	assert!(f.0.lock().unwrap().retry.is_none());
}

/// The test's embedding call: it never answers while `pending` is set.
struct Embedding {
	pending: bool,
}

#[async_trait::async_trait]
impl crate::ports::semantic::embedding::PendingEmbedding for Embedding {
	async fn embed(self: Box<Self>, _outside: &mut crate::OutsideTx) -> Result<Vec<f32>> {
		if self.pending {
			std::future::pending::<()>().await;
		}
		Ok(vec![0.1, 0.2, 0.3])
	}
}

#[rstest]
#[tokio::test]
async fn indexing_publishes_nothing_once_its_claim_was_lost() {
	let f = Fixture::default();
	f.0.lock().unwrap().claim_lost = true;
	let id = f.0.lock().unwrap().entry.id;
	assert!(run_process(&f, id).await.unwrap());
	let trace = f.trace();
	assert!(trace.contains(&"claim_lost".to_owned()), "{trace:?}");
	for effect in ["upsert", "digest", "ready", "failed", "defer"] {
		assert!(!f.has(effect), "a lost claim must not {effect}: {trace:?}");
	}
	assert_eq!(f.0.lock().unwrap().payload, None);
}

#[rstest]
#[tokio::test]
async fn indexing_defers_an_entry_whose_authority_changed_during_the_call() {
	let f = Fixture::default();
	f.0.lock().unwrap().revoke_during_call = true;
	let id = f.0.lock().unwrap().entry.id;
	assert!(run_process(&f, id).await.unwrap());
	let trace = f.trace();
	assert!(f.has("defer"), "{trace:?}");
	for effect in ["upsert", "digest", "ready"] {
		assert!(
			!f.has(effect),
			"a revoked entry must not {effect}: {trace:?}"
		);
	}
}
