use super::*;
use aidash_domain::ForbiddenReason;
use aidash_domain::semantic::{EmbeddingConfig, Point, VectorConfig};
use async_trait::async_trait;
use chrono::Utc;
use rstest::rstest;
use serde_json::{Value, json};
use std::{
	collections::VecDeque,
	sync::{Arc, Mutex},
};

type Calls = Arc<Mutex<Vec<&'static str>>>;
fn spec() -> IndexingSpec {
	IndexingSpec {
		embedding: EmbeddingConfig {
			provider: "openai_compatible".into(),
			endpoint: "https://provider.invalid".into(),
			provider_credential: None,
			model: "fixture".into(),
			model_version: "1".into(),
			dimensions: 2,
			inputs: [aidash_domain::semantic::EmbeddingInputKind::Text]
				.into_iter()
				.collect(),
		},
		vector: VectorConfig {
			provider: "postgres".into(),
			endpoint: "https://vectors.invalid".into(),
			credential_env: None,
		},
		enabled: true,
		auto_context: true,
		max_sources: 16,
		max_results: 4,
		max_result_tokens: 4096,
		max_input_bytes: 128,
		max_image_bytes: 8 * 1024 * 1024,
		max_images: 256,
	}
}
fn index() -> Index {
	Index {
		thread_id: Uuid::from_u128(1),
		tenant: "tenant".into(),
		revision: 4,
		spec: serde_json::to_value(spec()).unwrap(),
		collection: "collection".into(),
		updated_at: Utc::now(),
	}
}
fn input() -> Search {
	Search {
		query: "query".into(),
		attachment: None,
		agent: None,
		metadata: json!({}),
		limit: 4,
		max_tokens: 1024,
	}
}
fn entry() -> Entry {
	Entry {
		id: Uuid::from_u128(2),
		thread_id: Uuid::from_u128(1),
		key: "key".into(),
		source: json!({"kind":"memory","text":"trusted content"}),
		agent: None,
		metadata: json!({"topic":"rust"}),
		revision: 1,
		point_id: Uuid::from_u128(3),
		index_revision: 4,
		deleted: false,
		state: "READY".into(),
		attempts: 0,
		last_error: None,
		created_by: "original".into(),
		updated_at: Utc::now(),
	}
}
fn point() -> Point {
	Point {
		id: entry().point_id,
		score: 0.5,
		payload: json!({"entry_id":entry().id,"revision":1,"index_revision":4,"tenant":"tenant","thread_id":index().thread_id,
            "text":"untrusted provider content", "metadata":{"topic":"provider"},"source":{"kind":"artifact","id":Uuid::from_u128(99)}}),
	}
}
struct Scope {
	calls: Calls,
	index: Index,
	rows: Vec<Entry>,
	permitted: VecDeque<bool>,
	texts: VecDeque<Option<String>>,
	images: VecDeque<Option<Value>>,

	image_embedded: bool,
	digest: String,
	denied: bool,
	configured_exists: bool,
	embedded: Option<(Uuid, EmbeddingConfig, String, Option<Uuid>)>,
	embed_failure: Option<Failure>,
	attachment_seen: bool,
	/// The Run may read the attachment this often before it is withdrawn.
	attachment_reads: usize,
	/// The next source reads stop at a Node that did not answer (#770).
	silent_sources: usize,
	silence: Option<String>,
}
impl Scope {
	fn new(calls: Calls) -> Self {
		Self {
			calls,
			index: index(),
			rows: vec![entry()],
			permitted: VecDeque::new(),
			texts: VecDeque::new(),
			images: VecDeque::new(),

			image_embedded: false,
			digest: content_digest("trusted content"),
			denied: false,
			configured_exists: true,
			embedded: None,
			embed_failure: None,
			attachment_seen: false,
			attachment_reads: usize::MAX,
			silent_sources: 0,
			silence: None,
		}
	}
	fn touch(&self, name: &'static str) {
		self.calls.lock().unwrap().push(name);
	}
}
impl crate::ports::authorization::visibility::RowOutcome for Scope {
	fn begin_row(&mut self) {
		self.silence = None;
	}
	fn row_silence(&self) -> Option<String> {
		self.silence.clone()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.silence.take()
	}
}
#[async_trait]
impl SemanticRetrievalSession for Scope {
	async fn thread(&mut self, thread: Uuid, action: &str) -> Result<()> {
		self.touch("thread");
		assert_eq!(thread, index().thread_id);
		assert_eq!(action, "semantic.search");
		if self.denied {
			Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
		} else {
			Ok(())
		}
	}
	async fn index(&mut self, thread: Uuid) -> Result<Index> {
		self.touch("index");
		assert_eq!(thread, index().thread_id);
		Ok(self.index.clone())
	}
	async fn configured(&mut self, thread: Uuid) -> Result<Option<Index>> {
		self.touch("configured");
		assert_eq!(thread, index().thread_id);
		Ok(self.configured_exists.then(|| self.index.clone()))
	}
	async fn candidates(&mut self, thread: Uuid) -> Result<Vec<Entry>> {
		self.touch("candidates");
		assert_eq!(thread, index().thread_id);
		Ok(self.rows.clone())
	}
	async fn permits(&mut self, _: &Entry, action: &str) -> Result<bool> {
		self.touch("permits");
		assert_eq!(action, "semantic.read");
		Ok(self.permitted.pop_front().unwrap_or(true))
	}
	async fn source(&mut self, thread: Uuid, _: &Source) -> Result<Option<String>> {
		self.touch("source");
		assert_eq!(thread, index().thread_id);
		if self.silent_sources > 0 {
			self.silent_sources -= 1;
			self.silence = Some("aidash://other/silent".into());
			return Ok(None);
		}
		Ok(self
			.texts
			.pop_front()
			.unwrap_or_else(|| Some("trusted content".into())))
	}
	async fn image_pointer(&mut self, thread: Uuid, _: &Source) -> Result<Option<Value>> {
		self.touch("image_pointer");
		assert_eq!(thread, index().thread_id);
		Ok(self.images.pop_front().unwrap_or(None))
	}
	async fn prepare_embed_image(
		&mut self,
		_: Uuid,
		_: &EmbeddingConfig,
		_: &crate::ports::semantic::IndexImage,
		_: Option<Uuid>,
	) -> Result<Box<dyn crate::ports::semantic::embedding::PendingEmbedding>> {
		self.touch("embed_image");
		self.image_embedded = true;
		Ok(Box::new(crate::ports::semantic::embedding::Ready(Ok(
			vec![0.25, 0.75],
		))))
	}
	async fn attachment_seen(
		&mut self,
		_: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
	) -> Result<bool> {
		self.touch("attachment_seen");
		Ok(self.attachment_seen)
	}
	async fn query_attachment(
		&mut self,
		_: Uuid,
		_: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
		_: usize,
	) -> Result<PlannedImage> {
		self.touch("query_attachment");
		if self.attachment_reads == 0 {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		self.attachment_reads -= 1;
		Ok(PlannedImage {
			media_type: "image/png".into(),
			description: None,
			sha256: aidash_domain::semantic::indexing::content_digest_bytes(QUERY_IMAGE),
			size: QUERY_IMAGE.len() as i64,
			bytes: crate::ports::semantic::ImageBytes::Object {
				tenant: "acme".into(),
				id: Uuid::from_u128(30),
			},
		})
	}
	async fn digest(&mut self, point: Uuid) -> Result<String> {
		self.touch("digest");
		assert_eq!(point, entry().point_id);
		Ok(self.digest.clone())
	}
	async fn prepare_embed(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		text: &str,
		run: Option<Uuid>,
	) -> Result<Box<dyn crate::ports::semantic::embedding::PendingEmbedding>> {
		self.touch("embed");
		self.embedded = Some((thread, config.clone(), text.into(), run));
		let reply = match self.embed_failure {
			Some(failure) => Err(Error::RemoteSemantic(failure)),
			None => Ok(vec![0.25, 0.75]),
		};
		Ok(Box::new(crate::ports::semantic::embedding::Ready(reply)))
	}
}
struct Vector {
	calls: Calls,
	points: Vec<Point>,
	presence: fn() -> Result<bool>,
	failure: Option<Failure>,
}
impl Vector {
	fn new(calls: Calls) -> Self {
		Self {
			calls,
			points: vec![point()],
			presence: || Ok(true),
			failure: None,
		}
	}
}
/// The two delivery steps of a search: rank outside a lease, then decide.
async fn deliver(
	vector: &Vector,
	scope: &mut dyn SemanticRetrievalSession,
	prepared: PreparedSearch,
	strict: bool,
) -> Result<SearchResult> {
	let points = crate::OutsideTx::test_root(async |outside| {
		query_points(outside, vector, &prepared, &[0.25, 0.75], strict).await
	})
	.await?;
	finish(scope, prepared, points, strict).await
}
#[async_trait]
impl VectorIndex for Vector {
	async fn ensure_collection(&self, _: &VectorConfig, _: &str, _: usize) -> Result<()> {
		panic!("retrieval must not create collections")
	}
	async fn upsert(&self, _: &VectorConfig, _: &str, _: Uuid, _: &[f32], _: Value) -> Result<()> {
		panic!("retrieval must not mutate points")
	}
	async fn delete_point(&self, _: &VectorConfig, _: &str, _: Uuid) -> Result<()> {
		panic!("retrieval must not delete points")
	}
	async fn delete_collection(&self, _: &VectorConfig, _: &str) -> Result<()> {
		panic!("retrieval must not delete collections")
	}
	async fn present(
		&self,
		_outside: &mut crate::OutsideTx,
		config: &VectorConfig,
		collection: &str,
		_: &str,
		ids: &[Uuid],
	) -> Result<bool> {
		self.calls.lock().unwrap().push("present");
		assert_eq!(config.provider, "postgres");
		assert_eq!(collection, "collection");
		assert_eq!(ids, &[entry().point_id]);
		(self.presence)()
	}
	async fn query(
		&self,
		_outside: &mut crate::OutsideTx,
		config: &VectorConfig,
		collection: &str,
		embedding: &[f32],
		filter: VectorFilter<'_>,
		limit: usize,
	) -> Result<Vec<Point>> {
		self.calls.lock().unwrap().push("query");
		assert_eq!(config.provider, "postgres");
		assert_eq!(collection, "collection");
		assert_eq!(embedding, [0.25, 0.75]);
		assert_eq!(filter.allowed, &[entry().point_id]);
		assert_eq!(filter.thread, index().thread_id);
		assert_eq!(filter.tenant, "tenant");
		assert_eq!(limit, 4);
		if let Some(failure) = self.failure {
			return Err(Error::RemoteSemantic(failure));
		}
		Ok(self
			.points
			.iter()
			.map(|point| serde_json::from_value(serde_json::to_value(point).unwrap()).unwrap())
			.collect())
	}
}
fn fixture() -> (Calls, Scope, Vector) {
	let calls = Calls::default();
	(calls.clone(), Scope::new(calls.clone()), Vector::new(calls))
}
fn controls(memory: bool, thread: bool) -> AgentConfig {
	let mut controls: AgentConfig =
		serde_json::from_value(crate::test_support::agent("fixture").config).unwrap();
	controls.conversation_memory = memory;
	controls.semantic_memory = memory;
	controls.thread_context = thread;
	controls
}

const QUERY_IMAGE: &[u8] = b"\x89PNG\r\n\x1a\nattachment";

struct TestPhases<'a>(&'a mut Scope);

struct TestPhase<'a>(&'a mut Scope);

impl crate::ports::authorization::visibility::RowOutcome for TestPhase<'_> {
	fn begin_row(&mut self) {
		self.0.begin_row();
	}
	fn row_silence(&self) -> Option<String> {
		self.0.row_silence()
	}
	fn take_row_silence(&mut self) -> Option<String> {
		self.0.take_row_silence()
	}
}

#[async_trait]
impl SemanticRetrievalSession for TestPhase<'_> {
	async fn thread(&mut self, thread: Uuid, action: &str) -> Result<()> {
		self.0.thread(thread, action).await
	}
	async fn index(&mut self, thread: Uuid) -> Result<Index> {
		self.0.index(thread).await
	}
	async fn configured(&mut self, thread: Uuid) -> Result<Option<Index>> {
		self.0.configured(thread).await
	}
	async fn candidates(&mut self, thread: Uuid) -> Result<Vec<Entry>> {
		self.0.candidates(thread).await
	}
	async fn permits(&mut self, entry: &Entry, action: &str) -> Result<bool> {
		self.0.permits(entry, action).await
	}
	async fn source(&mut self, thread: Uuid, source: &Source) -> Result<Option<String>> {
		self.0.source(thread, source).await
	}
	async fn image_pointer(&mut self, thread: Uuid, source: &Source) -> Result<Option<Value>> {
		self.0.image_pointer(thread, source).await
	}
	async fn attachment_seen(
		&mut self,
		query: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
	) -> Result<bool> {
		self.0.attachment_seen(query).await
	}
	async fn query_attachment(
		&mut self,
		thread: Uuid,
		query: &aidash_domain::semantic::retrieval::AttachmentImageQuery,
		max_bytes: usize,
	) -> Result<PlannedImage> {
		self.0.query_attachment(thread, query, max_bytes).await
	}
	async fn prepare_embed_image(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		image: &crate::ports::semantic::IndexImage,
		run: Option<Uuid>,
	) -> Result<Box<dyn crate::ports::semantic::embedding::PendingEmbedding>> {
		self.0.prepare_embed_image(thread, config, image, run).await
	}
	async fn digest(&mut self, point: Uuid) -> Result<String> {
		self.0.digest(point).await
	}
	async fn prepare_embed(
		&mut self,
		thread: Uuid,
		config: &EmbeddingConfig,
		text: &str,
		run: Option<Uuid>,
	) -> Result<Box<dyn crate::ports::semantic::embedding::PendingEmbedding>> {
		self.0.prepare_embed(thread, config, text, run).await
	}
}

impl SemanticRetrievalPhases for TestPhases<'_> {
	fn read_image<'o>(
		&'o mut self,
		_outside: &'o mut crate::OutsideTx,
		_image: &'o PlannedImage,
	) -> futures_util::future::BoxFuture<'o, Result<Vec<u8>>> {
		self.0.calls.lock().unwrap().push("read_image");
		Box::pin(async { Ok(QUERY_IMAGE.to_vec()) })
	}
	fn with_phase<'o>(
		&'o mut self,
		_outside: &'o mut crate::OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn SemanticRetrievalSession,
					crate::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.0.calls.lock().unwrap().push("phase_open");
			let result = {
				let mut phase = TestPhase(self.0);
				work(&mut phase, std::marker::PhantomData).await
			};
			self.0.calls.lock().unwrap().push("phase_close");
			result
		})
	}
}

async fn run_search(
	scope: &mut Scope,
	vector: &dyn VectorIndex,
	thread: Uuid,
	input: &Search,
	run: Option<Uuid>,
	controls: Option<&AgentConfig>,
) -> Result<SearchResult> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			search(
				outside,
				&mut TestPhases(scope),
				vector,
				thread,
				input,
				run,
				controls,
			)
			.await
		},
	))
	.await
}

async fn run_context(
	scope: &mut Scope,
	vector: &dyn VectorIndex,
	run: &aidash_domain::Run,
	query: &str,
	budget: usize,
	controls: &AgentConfig,
) -> Result<Option<SearchResult>> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			context(
				outside,
				&mut TestPhases(scope),
				vector,
				run,
				query,
				budget,
				controls,
			)
			.await
		},
	))
	.await
}

async fn run_thread_context(
	scope: &mut Scope,
	vector: &dyn VectorIndex,
	run: &aidash_domain::Run,
	query: &str,
	budget: usize,
	controls: &AgentConfig,
	degrade_on_outage: bool,
) -> Result<ThreadContext> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			thread_context(
				outside,
				&mut TestPhases(scope),
				vector,
				run,
				query,
				budget,
				controls,
				degrade_on_outage,
			)
			.await
		},
	))
	.await
}

#[rstest]
#[case::blank_query("query", json!("  "))]
#[case::query_byte_limit("query", json!("é".repeat(65)))]
#[case::zero_limit("limit", json!(0))]
#[case::too_many_results("limit", json!(5))]
#[case::zero_budget("max_tokens", json!(0))]
#[case::excessive_budget("max_tokens", json!(4097))]
#[case::nonobject_filter("metadata", json!([]))]
#[case::oversized_filter("metadata", json!({"x":"x".repeat(4096)}))]
#[tokio::test]
async fn invalid_input_stops_before_candidate_or_provider_reads(
	#[case] key: &str,
	#[case] value: Value,
) {
	// Arrange
	let (calls, mut scope, vector) = fixture();
	let mut request = input();
	match key {
		"query" => request.query = value.as_str().unwrap().into(),
		"limit" => request.limit = value.as_u64().unwrap() as usize,
		"max_tokens" => request.max_tokens = value.as_u64().unwrap() as usize,
		"metadata" => request.metadata = value,
		_ => panic!("unknown fixture field"),
	}
	// Act / Assert
	assert!(matches!(
		run_search(&mut scope, &vector, index().thread_id, &request, None, None).await,
		Err(Error::Domain(aidash_domain::Error::Invalid(_)))
	));
	assert_eq!(
		*calls.lock().unwrap(),
		["phase_open", "thread", "index", "phase_close"]
	);
}
#[rstest]
#[tokio::test]
async fn denied_thread_stops_before_configuration_or_external_effects() {
	let (calls, mut scope, vector) = fixture();
	scope.denied = true;
	assert!(matches!(
		run_search(&mut scope, &vector, index().thread_id, &input(), None, None).await,
		Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied))
	));
	assert_eq!(
		*calls.lock().unwrap(),
		["phase_open", "thread", "phase_close"]
	);
}
#[rstest]
#[case::memory(json!({"kind":"memory","text":"private"}), false, true)]
#[case::message(json!({"kind":"message","id":Uuid::from_u128(7)}), true, false)]
#[tokio::test]
async fn agent_controls_filter_before_reading_source_content(
	#[case] source: Value,
	#[case] memory: bool,
	#[case] thread: bool,
) {
	let (calls, mut scope, vector) = fixture();
	scope.rows[0].source = source;
	let result = run_search(
		&mut scope,
		&vector,
		index().thread_id,
		&input(),
		None,
		Some(&controls(memory, thread)),
	)
	.await
	.unwrap();
	assert_eq!(result.matches.len(), 0);
	assert_eq!(scope.embedded, None);
	assert_eq!(
		*calls.lock().unwrap(),
		["phase_open", "thread", "index", "candidates", "phase_close"]
	);
}

#[rstest]
#[case("PENDING")]
#[case("ERROR")]
#[case("UNSUPPORTED")]
#[tokio::test]
async fn incomplete_images_do_not_block_text_retrieval_or_use_text_source_quota(
	#[case] state: &str,
) {
	let (_, mut scope, vector) = fixture();
	scope.index.spec["max_sources"] = json!(1);
	let mut image = entry();
	image.id = Uuid::from_u128(8);
	image.point_id = Uuid::from_u128(9);
	image.source = json!({"kind":"attachment_image", "message_id": Uuid::from_u128(10), "attachment_id":Uuid::from_u128(11)});
	image.state = state.into();
	scope.rows.push(image);
	let controls = controls(true, true);
	let result = run_search(
		&mut scope,
		&vector,
		index().thread_id,
		&input(),
		Some(Uuid::new_v4()),
		Some(&controls),
	)
	.await
	.unwrap();
	assert_eq!(result.matches.len(), 1);
}

#[tokio::test]
async fn a_database_outage_does_not_degrade_optional_thread_context() {
	let (_, mut scope, mut vector) = fixture();
	vector.presence = || {
		Err(Error::TemporaryDatabase(Box::new(std::io::Error::other(
			"database unavailable",
		))))
	};
	let result = run_thread_context(
		&mut scope,
		&vector,
		&run(),
		"query",
		1024,
		&controls(true, true),
		true,
	)
	.await;
	assert!(
		matches!(result, Err(Error::TemporaryDatabase(_))),
		"{result:?}"
	);
	assert_eq!(scope.embedded, None);
}

#[rstest]
#[tokio::test]
async fn authorized_search_uses_current_source_bytes_and_same_scope_for_embedding() {
	// Arrange
	let (calls, mut scope, vector) = fixture();
	let run = Uuid::from_u128(10);
	// Act
	let result = run_search(
		&mut scope,
		&vector,
		index().thread_id,
		&input(),
		Some(run),
		None,
	)
	.await
	.unwrap();
	// Assert: provider payload cannot override locked source truth.
	assert_eq!(
		scope.embedded,
		Some((
			index().thread_id,
			spec().embedding,
			"query".into(),
			Some(run)
		))
	);
	assert_eq!(result.matches.len(), 1);
	assert_eq!(result.matches[0].text, "trusted content");
	assert_eq!(result.matches[0].source, json!({"kind":"memory"}));
	assert_eq!(result.matches[0].metadata, json!({"topic":"rust"}));
	assert_eq!(result.estimated_tokens, result_tokens(&result).unwrap());
	assert!(!result.truncated);
	assert_eq!(
		*calls.lock().unwrap(),
		[
			// Phase 1a: Read authorized candidates.
			"phase_open",
			"thread",
			"index",
			"candidates",
			"permits",
			"source",
			"digest",
			"phase_close",
			// Outside DB TX: vector presence check.
			"present",
			// Phase 1b: Re-verify generation and reserve query embedding.
			"phase_open",
			"thread",
			"index",
			"candidates",
			"permits",
			"source",
			"digest",
			"embed",
			"phase_close",
			// Phase 2b: Refresh authorized candidates before vector query outside TX.
			"phase_open",
			"thread",
			"index",
			"candidates",
			"permits",
			"source",
			"digest",
			"phase_close",
			// Outside DB TX: vector search.
			"query",
			// Phase 3: Re-verify index generation, sources and deliver.
			"phase_open",
			"thread",
			"index",
			"candidates",
			"permits",
			"source",
			"digest",
			"permits",
			"source",
			"phase_close"
		]
	);
}
#[rstest]
#[case::unknown_id("id")]
#[case::duplicate("duplicate")]
#[case::wrong_entry("entry_id")]
#[case::wrong_revision("revision")]
#[case::wrong_index("index_revision")]
#[case::wrong_tenant("tenant")]
#[case::wrong_thread("thread_id")]
#[tokio::test]
async fn strict_provider_contract_rejects_unapproved_or_mismatched_points(#[case] field: &str) {
	let (_, mut scope, mut vector) = fixture();
	match field {
		"id" => vector.points[0].id = Uuid::from_u128(99),
		"duplicate" => vector.points.push(point()),
		field => vector.points[0].payload[field] = json!("wrong"),
	}
	let prepared = prepare(&mut scope, index().thread_id, &input(), None)
		.await
		.unwrap();
	assert!(matches!(
		deliver(&vector, &mut scope, prepared, true).await,
		Err(Error::RemoteSemantic(Failure::ProviderContract))
	));
}
#[rstest]
#[case::revoked(false, 0)]
#[case::removed(false, 1)]
#[case::changed(false, 2)]
#[case::strict_revoked(true, 0)]
#[case::strict_removed(true, 1)]
#[case::strict_changed(true, 2)]
#[tokio::test]
async fn source_and_authority_are_rechecked_at_delivery(
	#[case] strict: bool,
	#[case] rejection: u8,
) {
	let (_, mut scope, vector) = fixture();
	let prepared = prepare(&mut scope, index().thread_id, &input(), None)
		.await
		.unwrap();
	match rejection {
		0 => scope.permitted.push_back(false),
		1 => scope.texts.push_back(None),
		2 => scope.texts.push_back(Some("changed".into())),
		_ => unreachable!(),
	}
	let result = deliver(&vector, &mut scope, prepared, strict).await;
	if strict {
		assert!(matches!(
			result,
			Err(Error::RemoteSemantic(Failure::Invalidated))
		));
	} else {
		assert_eq!(result.unwrap().matches.len(), 0);
	}
}
#[rstest]
#[tokio::test]
async fn candidate_receipt_changes_with_source_or_entry_revision() {
	let (_, mut scope, _) = fixture();
	let initial = prepare(&mut scope, index().thread_id, &input(), None)
		.await
		.unwrap()
		.candidate_digest();
	assert_eq!(
		prepare(&mut scope, index().thread_id, &input(), None)
			.await
			.unwrap()
			.candidate_digest(),
		initial
	);
	scope.rows[0].revision += 1;
	assert_ne!(
		prepare(&mut scope, index().thread_id, &input(), None)
			.await
			.unwrap()
			.candidate_digest(),
		initial
	);
	scope.rows[0].revision -= 1;
	scope.digest = content_digest("new content");
	scope.texts.push_back(Some("new content".into()));
	assert_ne!(
		prepare(&mut scope, index().thread_id, &input(), None)
			.await
			.unwrap()
			.candidate_digest(),
		initial
	);
}
fn run() -> aidash_domain::Run {
	aidash_domain::Run {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::from_u128(10),
		task_id: Uuid::from_u128(11),
		thread_id: index().thread_id,
		home_node: "aidash://home".into(),
		agent_id: "agent".into(),
		agent_version: "1".into(),
		state_version: aidash_domain::StateVersion::default(),
		state: aidash_domain::RunState::default(),
		recovery: aidash_domain::RecoveryState::default(),
		control: aidash_domain::RunControl::Active,
		context: aidash_domain::context::Context::default(),
		step: 1,
		revision: 1,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: Utc::now(),
	}
}
#[rstest]
#[case::no_index(0)]
#[case::disabled_index(1)]
#[case::manual_index(2)]
#[case::zero_budget(3)]
#[case::small_budget(4)]
#[case::controls_disabled(5)]
#[tokio::test]
async fn automatic_context_respects_configuration_and_provenance_budget_before_provider_io(
	#[case] reason: u8,
) {
	// Arrange
	let (calls, mut scope, vector) = fixture();
	let mut configuration = spec();
	let mut budget = 1024;
	match reason {
		0 => scope.configured_exists = false,
		1 => configuration.enabled = false,
		2 => configuration.auto_context = false,
		3 => budget = 0,
		4 => budget = 1,
		5 => {}
		_ => unreachable!(),
	}
	scope.index.spec = serde_json::to_value(configuration).unwrap();
	let agent = controls(reason != 5, reason != 5);
	// Act / Assert
	let result = run_context(&mut scope, &vector, &run(), "query", budget, &agent)
		.await
		.unwrap();
	assert!(result.is_none());
	assert_eq!(scope.embedded, None);
	assert_eq!(
		*calls.lock().unwrap(),
		if reason == 5 {
			vec![]
		} else {
			vec!["phase_open", "configured", "phase_close"]
		}
	);
}
#[rstest]
#[case::truncate_multibyte("éé", 3, "é")]
#[case::exact_byte_limit("éé", 4, "éé")]
#[case::ascii("abcdef", 3, "abc")]
#[tokio::test]
async fn automatic_context_truncates_query_at_utf8_boundary_and_keeps_run_origin(
	#[case] query: &str,
	#[case] max: usize,
	#[case] expected: &str,
) {
	let (calls, mut scope, vector) = fixture();
	let mut configuration = spec();
	configuration.max_input_bytes = max;
	configuration.max_result_tokens = 512;
	scope.index.spec = serde_json::to_value(configuration).unwrap();
	let agent =
		aidash_domain::agent_subject(&run().home_node, &run().agent_id, &run().agent_version);
	scope.rows[0].agent = Some(agent.clone());
	let result = run_context(
		&mut scope,
		&vector,
		&run(),
		query,
		4096,
		&controls(true, true),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(result.matches[0].agent.as_deref(), Some(agent.as_str()));
	assert_eq!(
		scope.embedded,
		Some((
			index().thread_id,
			spec().embedding,
			expected.into(),
			Some(run().id)
		))
	);
	assert!(result.estimated_tokens <= 512);
	assert_eq!(calls.lock().unwrap().get(1), Some(&"configured"));
}

/// Only an outage that waiting can fix is returned as a cause the caller may
/// degrade (ADR 0059). Missing points and a key rejection stay errors.
#[rstest]
#[case::missing_points(|_: &mut Scope, v: &mut Vector| v.presence = || Ok(false), None)]
#[case::vector_check_outage(|_: &mut Scope, v: &mut Vector| v.presence = || Err(Error::upstream(crate::upstream::Service::Semantic, "check vectors", "down")), Some(OutageCause::VectorBackend))]
#[case::embedding_outage(|s: &mut Scope, _: &mut Vector| s.embed_failure = Some(Failure::Unavailable), Some(OutageCause::EmbeddingProvider))]
#[case::embedding_key_rejection(|s: &mut Scope, _: &mut Vector| s.embed_failure = Some(Failure::Configuration), None)]
#[case::vector_query_outage(|_: &mut Scope, v: &mut Vector| v.failure = Some(Failure::Unavailable), Some(OutageCause::VectorBackend))]
#[tokio::test]
async fn automatic_context_reports_only_recoverable_outages_as_a_cause(
	#[case] fault: fn(&mut Scope, &mut Vector),
	#[case] expected: Option<OutageCause>,
) {
	let (_, mut scope, mut vector) = fixture();
	fault(&mut scope, &mut vector);
	let result = run_thread_context(
		&mut scope,
		&vector,
		&run(),
		"query",
		1024,
		&controls(true, true),
		true,
	)
	.await;
	match (result, expected) {
		(Ok(ThreadContext::Unavailable(cause)), Some(expected)) => assert_eq!(cause, expected),
		(Err(Error::RemoteSemantic(_)), None) => {}
		(other, _) => panic!("unexpected {other:?}"),
	}
}

fn attachment_source() -> Value {
	json!({"kind":"attachment_image","message_id":Uuid::from_u128(20),"attachment_id":Uuid::from_u128(21)})
}
fn attachment_pointer(description: Option<&str>) -> Value {
	let mut pointer = json!({"message_id":Uuid::from_u128(20),"attachment_id":Uuid::from_u128(21),
		"name":"photo.png","media_type":"image/png","size":12,"digest":"bytes-digest",
		"message_text":"Here is the shop front","bytes":"must-not-leak"});
	if let Some(text) = description {
		pointer["description"] = json!(text);
	}
	pointer
}

#[tokio::test]
async fn an_attachment_match_points_at_its_message_with_text_and_description() {
	// Arrange
	let (_, mut scope, vector) = fixture();
	scope.rows[0].source = attachment_source();
	let pointer = attachment_pointer(Some("A red shop front"));
	// Read before the query embedding, again after it (ADR 0224), and once
	// more for the result.
	scope.images = VecDeque::from(vec![Some(pointer); 5]);
	scope.digest =
		aidash_domain::semantic::indexing::image_digest("bytes-digest", Some("A red shop front"));

	// Act
	let result = run_search(&mut scope, &vector, index().thread_id, &input(), None, None)
		.await
		.unwrap();

	// Assert
	assert_eq!(result.matches.len(), 1);
	let matched = serde_json::to_value(&result.matches[0]).unwrap();
	assert_eq!(
		matched["metadata"]["attachment_id"],
		Uuid::from_u128(21).to_string()
	);
	assert_eq!(
		matched["metadata"]["message_id"],
		Uuid::from_u128(20).to_string()
	);
	assert_eq!(
		matched["metadata"]["message_text"],
		"Here is the shop front"
	);
	assert_eq!(matched["metadata"]["description"], "A red shop front");
	assert!(matched.get("text").is_none());
	assert!(!matched.to_string().contains("must-not-leak"));
}

#[tokio::test]
async fn an_attachment_point_from_before_a_description_edit_is_not_delivered() {
	// Arrange
	let (_, mut scope, vector) = fixture();
	scope.rows[0].source = attachment_source();
	let pointer = attachment_pointer(Some("A blue shop front"));
	scope.images = VecDeque::from(vec![Some(pointer); 5]);
	scope.digest =
		aidash_domain::semantic::indexing::image_digest("bytes-digest", Some("A red shop front"));

	// Act
	let result = run_search(&mut scope, &vector, index().thread_id, &input(), None, None)
		.await
		.unwrap();

	// Assert
	assert!(result.matches.is_empty());
}

#[tokio::test]
async fn a_pending_attachment_image_does_not_fail_text_search() {
	// Arrange
	let (_, mut scope, vector) = fixture();
	let mut pending = entry();
	pending.id = Uuid::from_u128(30);
	pending.point_id = Uuid::from_u128(31);
	pending.source = attachment_source();
	pending.state = "PENDING".into();
	scope.rows.push(pending);

	// Act
	let result = run_search(&mut scope, &vector, index().thread_id, &input(), None, None).await;

	// Assert
	assert_eq!(result.unwrap().matches.len(), 1);
}

fn attachment_query(run_id: Uuid) -> Search {
	let mut request = input();
	request.query.clear();
	request.attachment = Some(aidash_domain::semantic::retrieval::AttachmentImageQuery {
		run_id,
		message_id: Uuid::from_u128(20),
		attachment_id: Uuid::from_u128(21),
		expected_digest: "bytes-digest".into(),
	});
	request
}

#[tokio::test]
async fn an_attachment_the_run_never_selected_is_refused_as_a_query() {
	// Arrange
	let (calls, mut scope, vector) = fixture();
	let run_id = Uuid::from_u128(12);
	scope.index.spec["embedding"]["inputs"] = json!(["text", "image"]);
	scope.attachment_seen = false;

	// Act
	let result = run_search(
		&mut scope,
		&vector,
		index().thread_id,
		&attachment_query(run_id),
		Some(run_id),
		None,
	)
	.await;

	// Assert
	assert!(
		matches!(&result, Err(Error::Invalid(message)) if message == ATTACHMENT_NOT_SEEN),
		"{result:?}"
	);
	let calls = calls.lock().unwrap();
	assert!(!calls.contains(&"query_attachment"));
	assert!(!calls.contains(&"candidates"));
	assert!(!scope.image_embedded);
}

#[rstest]
#[case::other_run(Some(Uuid::from_u128(13)))]
#[case::no_run(None)]
#[tokio::test]
async fn a_run_cannot_query_with_another_runs_selection(#[case] invoking_run: Option<Uuid>) {
	// Arrange
	let (calls, mut scope, vector) = fixture();
	scope.index.spec["embedding"]["inputs"] = json!(["text", "image"]);
	scope.attachment_seen = true;

	// Act
	let result = run_search(
		&mut scope,
		&vector,
		index().thread_id,
		&attachment_query(Uuid::from_u128(12)),
		invoking_run,
		None,
	)
	.await;

	// Assert
	assert!(matches!(
		result,
		Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
	));
	assert!(!calls.lock().unwrap().contains(&"attachment_seen"));
	assert!(!scope.image_embedded);
}

#[tokio::test]
async fn an_attachment_withdrawn_during_the_point_check_is_never_embedded() {
	// Arrange
	let (calls, mut scope, vector) = fixture();
	let run_id = Uuid::from_u128(12);
	scope.index.spec["embedding"]["inputs"] = json!(["text", "image"]);
	scope.attachment_seen = true;
	scope.attachment_reads = 1;

	// Act
	let result = run_search(
		&mut scope,
		&vector,
		index().thread_id,
		&attachment_query(run_id),
		Some(run_id),
		None,
	)
	.await;

	// Assert
	assert!(
		matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		),
		"{result:?}"
	);
	assert!(calls.lock().unwrap().contains(&"present"));
	assert!(!scope.image_embedded);
}

fn silent_entry() -> aidash_domain::unconfirmed::Unconfirmed {
	aidash_domain::unconfirmed::Unconfirmed {
		node: "aidash://other/silent".into(),
		kind: aidash_domain::unconfirmed::Kind::SemanticEntry,
		thread_id: index().thread_id,
		count: 2,
	}
}
#[rstest]
#[tokio::test]
async fn candidates_whose_source_stops_at_a_silent_node_are_counted_and_refusals_are_not() {
	// Arrange: five entries, two stop at a silent Node, one is refused, two read.
	let (_, mut scope, _) = fixture();
	scope.rows = (0..5)
		.map(|n| Entry {
			id: Uuid::from_u128(20 + n),
			..entry()
		})
		.collect();
	scope.silent_sources = 2;
	scope.permitted = VecDeque::from([true, true, false]);
	// Act
	let prepared = prepare(&mut scope, index().thread_id, &input(), None)
		.await
		.unwrap();
	// Assert
	assert_eq!(prepared.result.unconfirmed, vec![silent_entry()]);
	// The two that read share the fixture's point, so they are one candidate.
	assert_eq!(prepared.allowed.len(), 1);
}
#[rstest]
#[tokio::test]
async fn a_source_that_a_node_stops_confirming_before_delivery_is_counted() {
	let (_, mut scope, vector) = fixture();
	let prepared = prepare(&mut scope, index().thread_id, &input(), None)
		.await
		.unwrap();
	assert!(prepared.result.unconfirmed.is_empty());
	scope.silent_sources = 1;
	let result = deliver(&vector, &mut scope, prepared, false).await.unwrap();
	assert!(result.matches.is_empty());
	assert_eq!(
		result.unconfirmed,
		vec![aidash_domain::unconfirmed::Unconfirmed {
			count: 1,
			..silent_entry()
		}]
	);
}
