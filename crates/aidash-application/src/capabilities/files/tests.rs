use super::*;
use crate::capabilities::pod::tests::{Runtime, context};
use crate::ports::capabilities::files::{Limits, StoredFiles, VolumeIdentity};
use aidash_domain::ForbiddenReason;
use aidash_domain::capabilities::faults::{PodCause, RunnerAnswer};
use aidash_domain::tool::ReceiptRefusal;
use aidash_domain::{policy::Resource, registry::Entry};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use std::collections::BTreeSet;
use std::sync::Arc;
#[test]
fn stale_read_finishes_with_an_actionable_refusal() {
	use crate::ports::capabilities::execution_pod::{ExecutionPodErrorCode, PodOutage};
	let outage = |code| {
		Error::Port(Box::new(PodOutage {
			code,
			message: "Runner cannot use the placement".into(),
			may_have_run: true,
		}))
	};
	let err = stale_read(outage(ExecutionPodErrorCode::StaleGeneration));
	assert!(matches!(err, Error::StaleTaskPodRead));
	assert!(err.to_string().contains("STALE_TASK_POD_READ"));
	assert!(err.to_string().contains("published attachment"));
	assert!(matches!(
		stale_read(outage(ExecutionPodErrorCode::PodUnavailable)),
		Error::Port(_)
	));
}

async fn invoke(
	scope: &mut Scope,
	run: &RunMetadata,
	name: &str,
	input: Value,
	key: &str,
) -> Result<Envelope> {
	let mut invocation = crate::OutsideTx::test_root(async |outside| {
		super::invoke(scope, run, name, input.clone(), key).await
	})
	.await?;
	if let Invocation::Read(query) = invocation {
		let answer = query.run(scope).await?;
		scope.drawn = Some((query.key(), answer));
		invocation = crate::OutsideTx::test_root(async |outside| {
			super::invoke(scope, run, name, input, key).await
		})
		.await?;
	}
	match invocation {
		Invocation::Complete(result) => Ok(result),
		Invocation::DrawPage | Invocation::Pod(_) | Invocation::Read(_) => {
			panic!("expected a Working Area result")
		}
	}
}

/// Plan a read under the authority, then answer it as its owner does.
async fn settle(scope: &mut Scope, planned: Attempt<Value>) -> Result<Value> {
	match planned {
		Attempt::Done(value) => Ok(value),
		Attempt::Read(query) => match query.run(scope).await? {
			StoredAnswer::Value(value) => Ok(value),
			StoredAnswer::Files(_) => panic!("expected a tool result"),
		},
	}
}
async fn read(scope: &mut Scope, area: &Area, input: FileRead) -> Result<Value> {
	let planned = stored::read(scope, area, input).await?;
	settle(scope, planned).await
}
async fn search(scope: &mut Scope, area: &Area, input: FileSearch) -> Result<Value> {
	let planned = stored::search(scope, area, input).await?;
	settle(scope, planned).await
}

/// The one request row the fake keeps.
type RequestRow = std::sync::Arc<std::sync::Mutex<Option<(Uuid, String, Value)>>>;

/// Records a claim's volume in that row, as the store does: the first stays.
struct Claims(RequestRow);

#[async_trait::async_trait]
impl PatchClaims for Claims {
	async fn record_volume(
		&self,
		key: Uuid,
		digest: &str,
		claim: Uuid,
		volume: VolumeIdentity,
	) -> Result<ClaimVolume> {
		let mut row = self.0.lock().unwrap();
		let (_, _, value) = row
			.as_mut()
			.filter(|(k, d, _)| *k == key && d == digest)
			.expect("the claim is cached before it is dispatched");
		let mut pending = PendingPatch::from_row(value)?.expect("a pending claim");
		assert_eq!(pending.claim, claim);
		if let Some(found) = pending.volume.clone() {
			return Ok(ClaimVolume::Found(found));
		}
		pending.volume = Some(volume.clone());
		*value = pending.row();
		Ok(ClaimVolume::Recorded(volume))
	}
}

/// Runs a deferred call with no transaction held, as the server does.
/// The end a sent patch came to, before settlement writes its receipt.
fn unsettled(completed: &CompletedPodFile) -> Option<&PodEnd> {
	match &completed.result {
		PodFileResult::Unsettled(end) => Some(end),
		_ => None,
	}
}

async fn run_outside(
	call: Box<DeferredPodFile>,
	run: &RunMetadata,
	rows: &RequestRow,
) -> Result<CompletedPodFile> {
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| call.execute(outside, run, &Claims(rows.clone())).await,
	))
	.await
}

struct Scope {
	bytes: Vec<u8>,
	/// What a file holds when it is not the default `bytes`, by path.
	contents: std::collections::BTreeMap<String, Vec<u8>>,
	opens: usize,
	/// Reference records revoked since the Area was given their files.
	revoked: BTreeSet<Uuid>,
	/// Calls that asked whether Reference records are still usable.
	reference_queries: usize,
	search_seconds: u64,
	open_delay: std::time::Duration,

	snapshot: Option<aidash_domain::registry::bindings::BindingSnapshot>,
	area: Option<Area>,
	deny_entry: Option<String>,
	deny_pinned: Option<String>,
	changed: Option<String>,
	/// `(kind, cancel, input)` of every operation control request.
	polled: Vec<(String, bool, Value)>,
	control_result: Option<Value>,

	cache_entry: RequestRow,
	references: Vec<FileEntry>,
	/// The Run's Reference Documents, and the range reads made of them.
	documents: Vec<FileEntry>,
	document_ranges: Vec<(Uuid, u64, u64)>,
	/// What the owner of this authority drew, and the query it drew it for.
	drawn: Option<(String, StoredAnswer)>,
	/// The Reference Document pages drawn; `None` where no page may be drawn.
	rendered: Option<Vec<(Uuid, u32)>>,
	pod: Option<PodContext>,
	policy_revision: i64,
	deny_pod: bool,
	storage_write_hold: Option<crate::CapacityPending>,
	local_node: &'static str,
}
#[async_trait::async_trait]
impl FileScopePort for Scope {
	fn local_node(&self) -> &str {
		self.local_node
	}
	fn binding_snapshot(&self) -> Result<&aidash_domain::registry::bindings::BindingSnapshot> {
		self.snapshot
			.as_ref()
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
	}
	fn limits(&self) -> Result<Limits> {
		Ok(Limits {
			read_bytes: 16,
			search_bytes: 10_000,
			search_seconds: self.search_seconds,
		})
	}
	fn policy_revision(&self) -> i64 {
		self.policy_revision
	}
	fn resource(&self, _kind: &str, _id: &str, _attributes: Value) -> Resource {
		assert!(self.snapshot.is_some());
		Resource {
			tenant: "tenant".into(),
			kind: _kind.into(),
			id: _id.into(),
			attributes: _attributes,
		}
	}
	async fn entry(&mut self, reference: &EntityRef, _: &str) -> Result<Entry> {
		if self.deny_entry.as_deref() == Some(reference.id.as_str()) {
			return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
		}
		let snapshot = self.binding_snapshot()?;
		let mut current = snapshot
			.definitions
			.iter()
			.find(|saved| {
				saved.identity.registry_deployment == snapshot.agent.registry_deployment
					&& saved.identity.local() == *reference
			})
			.unwrap()
			.definition
			.clone();
		if self.changed.as_deref() == Some(reference.id.as_str()) {
			current.tags.push("changed".into());
		}
		Ok(current)
	}
	async fn check_pinned(&mut self, entry: &Entry) -> Result<()> {
		if self.deny_pinned.as_deref() == Some(entry.id.as_str()) {
			return Err(Error::ForbiddenBecause(
				ForbiddenReason::CapabilityUnapproved,
			));
		}
		Ok(())
	}
	async fn effective(&mut self, reference: &EntityRef) -> Result<Entry> {
		// Only a page image reads the Run's model; it sees images.
		assert!(self.rendered.is_some(), "unexpected effective effect");
		let mut entry = self
			.binding_snapshot()?
			.definitions
			.iter()
			.find(|saved| saved.identity.local() == *reference)
			.unwrap()
			.definition
			.clone();
		if entry.kind == "model" {
			entry.config["modalities"] = json!(["text", "image"]);
			let now = chrono::Utc::now();
			entry.config["media_routes"] = json!([{
				"tag": "fixture/png", "formats": ["image/png"], "source": "fixture",
				"verified_at": now, "expires_at": now + chrono::Duration::hours(1)
			}]);
		}
		Ok(entry)
	}
	async fn render_page(
		&mut self,
		file: &FileEntry,
		page: &aidash_domain::capabilities::extraction::PageTarget,
	) -> Result<Option<PageView>> {
		Ok(self
			.render_reference_document_page(file, page)
			.await?
			.map(|(_, view)| view))
	}
	async fn render_reference_document_page(
		&mut self,
		file: &FileEntry,
		page: &aidash_domain::capabilities::extraction::PageTarget,
	) -> Result<
		Option<(
			aidash_domain::registry::DocumentOriginal,
			aidash_domain::capabilities::extraction::PageView,
		)>,
	> {
		self.rendered
			.as_mut()
			.expect("a page image was drawn")
			.push((file.file_id, page.page));
		if page.text_only {
			return Ok(Some((
				aidash_domain::registry::DocumentOriginal {
					digest: "b".repeat(64),
					size: 4096,
				},
				PageView::Text {
					content: "Revenue, Expenses".into(),
					truncated: false,
					page_count: Some(9),
				},
			)));
		}
		Ok(Some((
			aidash_domain::registry::DocumentOriginal {
				digest: "b".repeat(64),
				size: 4096,
			},
			aidash_domain::capabilities::extraction::PageView::Image(
				aidash_domain::capabilities::extraction::RenderedPage {
					digest: "c".repeat(64),
					size: 120,
					page_count: Some(9),
				},
			),
		)))
	}
	async fn require(&mut self, _resource: &Resource, _action: &str) -> Result<()> {
		assert!(self.snapshot.is_some());
		Ok(())
	}
	async fn for_run(&mut self, _run: &RunMetadata) -> Result<Area> {
		Ok(self.area.as_ref().expect("admitted area").clone())
	}
	async fn pod(&mut self, _: &RunMetadata) -> Result<Option<PodContext>> {
		if self.deny_pod {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		Ok(self.pod.clone())
	}
	async fn storage_write_hold(
		&mut self,
		_: &RunMetadata,
	) -> Result<Option<crate::CapacityPending>> {
		Ok(self.storage_write_hold.clone())
	}
	async fn scratch_source(
		&mut self,
		_: &RunMetadata,
		task: Option<&str>,
		query: &ScratchQuery,
	) -> Result<ScratchSource> {
		let Some(target) = task else {
			return Ok(ScratchSource::Own);
		};
		// The Server reads with the Run's transaction released and answers the
		// repeated call from that; this fake reads at once from its own root.
		let pod = self.pod.as_ref().unwrap();
		let value = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| query.run(outside, pod).await,
		))
		.await?;
		Ok(ScratchSource::Elsewhere {
			value,
			read: json!({"source":"task_layer","task":target,"live":true}),
			unfolded: Vec::new(),
		})
	}
	async fn bound_references(&mut self, _: &AgentConfig) -> Result<Vec<FileEntry>> {
		Ok(self.references.clone())
	}
	async fn reference_documents(&mut self, _: &RunMetadata) -> Result<Vec<FileEntry>> {
		Ok(self.documents.clone())
	}
	async fn reference_document_range(
		&mut self,
		file: &FileEntry,
		offset: u64,
		limit: u64,
	) -> Result<Vec<u8>> {
		self.document_ranges.push((file.file_id, offset, limit));
		let bytes = self.contents.get(&file.path).expect("document text");
		let start = offset as usize;
		let end = bytes.len().min(start + limit as usize);
		Ok(bytes[start..end].to_vec())
	}
	async fn authorize(&mut self, _area: &Area, action: &str) -> Result<()> {
		assert!(matches!(action, "file.read" | "file.write"));
		Ok(())
	}
	async fn execute(
		&mut self,
		action: Action<'_>,
		_area: &mut Area,
		input: Value,
		_key: &str,
	) -> Result<Attempt<Value>> {
		match action {
			Action::Control { kind, cancel } => {
				self.polled.push((kind.to_owned(), cancel, input));
				Ok(self
					.control_result
					.clone()
					.unwrap_or(json!({"status": "running"}))
					.into())
			}
			_ => panic!("unexpected execute effect"),
		}
	}
	async fn output(&mut self, _area: &Area, _id: Uuid) -> Result<Option<(String, i64, String)>> {
		panic!("unexpected output effect")
	}
	fn stored(&mut self, query: &StoredQuery) -> Result<Option<StoredAnswer>> {
		Ok(self
			.drawn
			.take()
			.filter(|(key, _)| *key == query.key())
			.map(|(_, answer)| answer))
	}
	async fn reference_document_text(&mut self, file: &FileEntry) -> Result<Vec<u8>> {
		self.opens += 1;
		Ok(self.contents.get(&file.path).unwrap_or(&self.bytes).clone())
	}
	async fn unusable_references(&mut self, ids: &[Uuid]) -> Result<BTreeSet<Uuid>> {
		self.reference_queries += 1;
		Ok(ids
			.iter()
			.copied()
			.filter(|id| self.revoked.contains(id))
			.collect())
	}
	async fn cached(&mut self, key: Uuid, digest: &str) -> Result<Option<Value>> {
		Ok(self
			.cache_entry
			.lock()
			.unwrap()
			.as_ref()
			.filter(|(k, d, _)| *k == key && d == digest)
			.map(|(_, _, v)| v.clone()))
	}
	async fn cache(&mut self, key: Uuid, digest: &str, result: &Value) -> Result<()> {
		*self.cache_entry.lock().unwrap() = Some((key, digest.to_owned(), result.clone()));
		Ok(())
	}
	async fn complete_patch(
		&mut self,
		key: Uuid,
		digest: &str,
		claim: &PendingPatch,
		result: &Value,
	) -> Result<()> {
		assert_eq!(self.cached(key, digest).await?, Some(claim.row()));
		self.cache(key, digest, result).await
	}
}
#[async_trait::async_trait]
impl StoredFiles for Scope {
	async fn read_range(&mut self, file: &FileEntry, offset: u64, limit: u64) -> Result<Vec<u8>> {
		self.opens += 1;
		tokio::time::sleep(self.open_delay).await;
		let bytes = self.contents.get(&file.path).unwrap_or(&self.bytes);
		let start = bytes.len().min(offset as usize);
		let end = bytes.len().min(start.saturating_add(limit as usize));
		Ok(bytes[start..end].to_vec())
	}
}
fn fixture(bytes: &[u8]) -> (Scope, Area, FileEntry) {
	let file = FileEntry {
		file_id: Uuid::new_v4(),
		path: "notes.txt".into(),
		digest: "digest".into(),
		size: bytes.len() as u64,
		media_type: "text/plain".into(),
		scope: FileScope::Working,
		provenance: json!({}),
	};
	let area = Area {
		id: Uuid::new_v4(),
		tenant: "tenant".into(),
		home_node: "home".into(),
		thread_id: Uuid::new_v4(),
		agent_id: "agent".into(),
		owner: "alice".into(),
		generation: 7,
		revision: 4,
		epoch: 2,
		state: "active".into(),
		manifest: json!([file]),
		constraints: json!([]),
	};
	(
		Scope {
			bytes: bytes.to_vec(),
			contents: Default::default(),
			opens: 0,
			revoked: BTreeSet::new(),
			reference_queries: 0,
			search_seconds: 5,
			open_delay: std::time::Duration::ZERO,

			snapshot: None,
			area: None,
			deny_entry: None,
			deny_pinned: None,
			changed: None,
			polled: vec![],
			control_result: None,

			cache_entry: RequestRow::default(),
			references: Vec::new(),
			documents: Vec::new(),
			document_ranges: Vec::new(),
			drawn: None,
			rendered: None,
			pod: None,
			policy_revision: 0,
			deny_pod: false,
			storage_write_hold: None,
			local_node: "aidash://local",
		},
		area,
		file,
	)
}
fn selection(
	file: &FileEntry,
	representation: Representation,
	offset: Option<usize>,
	max_bytes: Option<usize>,
) -> FileRead {
	FileRead {
		visual: None,
		file_id: file.file_id,
		representation,
		offset,
		max_bytes,
		expected_digest: Some(file.digest.clone()),
		page: None,
	}
}
#[tokio::test]
async fn byte_pages_never_split_a_utf8_character() {
	let (mut scope, area, file) = fixture("a界b".as_bytes());
	let result = read(
		&mut scope,
		&area,
		selection(&file, Representation::Text, None, Some(3)),
	)
	.await
	.unwrap();
	assert_eq!(result["content"], "a");
	assert_eq!(result["next_offset"], 1);
	assert_eq!(result["truncated"], true);
	assert_eq!(scope.opens, 1);
	let result = read(
		&mut scope,
		&area,
		selection(&file, Representation::Text, Some(1), Some(4)),
	)
	.await
	.unwrap();
	assert_eq!(result["content"], "界b");
	assert_eq!(result["next_offset"], Value::Null);
	assert_eq!(result["truncated"], false);
}
#[tokio::test]
async fn a_page_too_small_for_the_next_character_fails_without_a_stalled_cursor() {
	let (mut scope, area, file) = fixture("界".as_bytes());
	let error = read(
		&mut scope,
		&area,
		selection(&file, Representation::Text, None, Some(2)),
	)
	.await
	.unwrap_err();
	assert_eq!(error.pod_fault(), Some(&PodFault::ReadBudget));
}
#[tokio::test]
async fn an_offset_inside_a_character_snaps_back_and_never_discloses_corrupted_text() {
	let (mut scope, area, file) = fixture("界".as_bytes());
	// A budget for the whole character reports the boundary it used.
	let result = read(
		&mut scope,
		&area,
		selection(&file, Representation::Text, Some(1), Some(3)),
	)
	.await
	.unwrap();
	assert_eq!(result["content"], "界");
	assert_eq!(result["input_correction"]["field"], "offset");
	assert_eq!(result["input_correction"]["requested"], 1);
	assert_eq!(result["input_correction"]["used"], 0);
	// A budget too small for the character still fails instead of returning bytes.
	let error = read(
		&mut scope,
		&area,
		selection(&file, Representation::Text, Some(1), Some(2)),
	)
	.await
	.unwrap_err();
	assert_eq!(error.pod_fault(), Some(&PodFault::ReadBudget));
}
#[tokio::test]
async fn metadata_does_not_open_file_contents() {
	let (mut scope, area, file) = fixture(b"private");
	let result = read(
		&mut scope,
		&area,
		selection(&file, Representation::Metadata, None, None),
	)
	.await
	.unwrap();
	assert_eq!(result["metadata"]["file_id"], json!(file.file_id));
	assert_eq!(result["digest"], "digest");
	assert_eq!(result.get("content"), None);
	assert_eq!(scope.opens, 0);
}
#[tokio::test]
async fn a_changed_manifest_invalidates_search_before_any_file_is_opened() {
	let (mut scope, area, _) = fixture(b"needle");
	let hash = aidash_domain::registry::rules::digest(&json!([
		"needle",
		SearchMode::Literal,
		FileScope::Working,
		Option::<String>::None
	]));
	let cursor = Cursor {
		area: area.id,
		generation: area.generation,
		revision: area.revision - 1,
		query: hash,
		file: 0,
		line: 0,
	};
	let input = FileSearch {
		query: "needle".into(),
		mode: SearchMode::Literal,
		scope: FileScope::Working,
		path: None,
		cursor: Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor).unwrap())),
		limit: Some(1),
	};
	let error = search(&mut scope, &area, input).await.unwrap_err();
	assert_eq!(error.pod_fault(), Some(&PodFault::StaleCursor));
	assert_eq!(scope.opens, 0);
}
#[tokio::test]
async fn search_reconnection_resumes_at_the_first_undelivered_match() {
	let (mut scope, area, _) = fixture(b"needle one\nneedle two\n");
	let input = FileSearch {
		query: "needle".into(),
		mode: SearchMode::Literal,
		scope: FileScope::Working,
		path: None,
		cursor: None,
		limit: Some(1),
	};
	let first = search(&mut scope, &area, input.clone()).await.unwrap();
	let cursor = first["next_cursor"].as_str().unwrap().to_owned();
	let second = search(
		&mut scope,
		&area,
		FileSearch {
			cursor: Some(cursor),
			..input
		},
	)
	.await
	.unwrap();
	assert_eq!(first["matches"].as_array().unwrap().len(), 1);
	assert_eq!(first["matches"][0]["location"]["line"], 1);
	assert_eq!(first["truncated"], true);
	assert_eq!(second["matches"].as_array().unwrap().len(), 1);
	assert_eq!(second["matches"][0]["location"]["line"], 2);
	assert_eq!(second["next_cursor"], Value::Null);
}

#[rstest::rstest]
#[case::references("references")]
#[case::reference_documents("reference_documents")]
#[tokio::test]
async fn reference_search_starts_at_page_one_for_blank_cursors(#[case] source: &str) {
	let (mut scope, run, _) = invoke_fixture("file_search", json!({}));
	let text = "abc\nabc\n";
	scope.bytes = text.as_bytes().to_vec();
	scope.documents = vec![reference_document("notes.pdf", text)];
	let mut input = json!({"scope":source,"mode":"literal","query":"abc","limit":1});
	let first = invoke(&mut scope, &run, "file_search", input.clone(), "request")
		.await
		.unwrap()
		.result;
	assert_eq!(first["matches"][0]["location"]["line"], 1);
	for blank in ["", " \t\n"] {
		input["cursor"] = json!(blank);
		let page = invoke(&mut scope, &run, "file_search", input.clone(), "request")
			.await
			.unwrap();
		assert_eq!(page.result, first);
	}

	input["cursor"] = json!("invalid!");
	assert!(matches!(
		invoke(&mut scope, &run, "file_search", input.clone(), "request").await,
		Err(error) if error.pod_fault() == Some(&PodFault::InvalidCursor)
	));

	input["cursor"] = first["next_cursor"].clone();
	let second = invoke(&mut scope, &run, "file_search", input.clone(), "request")
		.await
		.unwrap()
		.result;
	assert_eq!(second["matches"][0]["location"]["line"], 2);
	assert_eq!(second["next_cursor"], Value::Null);

	input["query"] = json!("other");
	assert!(matches!(
		invoke(&mut scope, &run, "file_search", input, "request").await,
		Err(error) if error.pod_fault() == Some(&PodFault::StaleCursor)
	));
}

fn three_files(area: &mut Area) {
	let file = files(area).unwrap().remove(0);
	area.manifest = json!(["a.md", "b.md", "c.md"].map(|path| FileEntry {
		file_id: Uuid::new_v4(),
		path: path.into(),
		..file.clone()
	}));
}
#[tokio::test]
async fn an_empty_query_lists_every_path_only_in_path_mode() {
	let (mut scope, mut area, _) = fixture(b"needle");
	three_files(&mut area);
	let input = FileSearch {
		query: String::new(),
		mode: SearchMode::Path,
		scope: FileScope::Working,
		path: None,
		cursor: None,
		limit: None,
	};
	let listed = search(&mut scope, &area, input.clone()).await.unwrap();
	assert_eq!(listed["matches"].as_array().unwrap().len(), 3, "{listed}");
	assert_eq!(listed["matches"][2]["path"], "c.md");
	assert_eq!(scope.opens, 0);
	let refused = search(
		&mut scope,
		&area,
		FileSearch {
			mode: SearchMode::Literal,
			..input
		},
	)
	.await
	.unwrap_err();
	assert_eq!(refused.pod_fault(), Some(&PodFault::InvalidSearchBudget));
}
#[tokio::test]
async fn a_search_out_of_time_returns_what_it_found_and_how_to_continue() {
	let (mut scope, mut area, _) = fixture(b"needle");
	three_files(&mut area);
	scope.search_seconds = 1;
	scope.open_delay = std::time::Duration::from_millis(500);
	let input = FileSearch {
		query: "needle".into(),
		mode: SearchMode::Literal,
		scope: FileScope::Working,
		path: None,
		cursor: None,
		limit: None,
	};
	let first = search(&mut scope, &area, input.clone()).await.unwrap();
	assert_eq!(first["truncated"], true, "{first}");
	let found = first["matches"].as_array().unwrap().len();
	assert!((1..3).contains(&found), "{first}");
	let second = search(
		&mut scope,
		&area,
		FileSearch {
			cursor: first["next_cursor"].as_str().map(str::to_owned),
			..input
		},
	)
	.await
	.unwrap();
	let rest = second["matches"].as_array().unwrap();
	assert!(!rest.is_empty(), "{second}");
	assert_eq!(
		rest.last().unwrap()["path"],
		if second["truncated"] == true {
			"b.md"
		} else {
			"c.md"
		}
	);
}
#[tokio::test]
async fn one_very_long_line_does_not_stop_a_search_of_everything_else() {
	let (mut scope, area, _) = fixture(&vec![b'x'; 70_000]);
	let input = FileSearch {
		query: "needle".into(),
		mode: SearchMode::Literal,
		scope: FileScope::Working,
		path: None,
		cursor: None,
		limit: None,
	};
	let found = search(&mut scope, &area, input.clone()).await.unwrap();
	assert_eq!(found["unavailable"][0]["error"], "SEARCH_LINE_LIMIT");
	assert_eq!(found["truncated"], false);
	let selected = search(
		&mut scope,
		&area,
		FileSearch {
			path: Some("notes.txt".into()),
			..input
		},
	)
	.await
	.unwrap_err();
	assert_eq!(selected.pod_fault(), Some(&PodFault::SearchLineLimit));
}
#[tokio::test]
async fn a_full_page_is_returned_with_a_cursor_when_the_next_file_has_a_very_long_line() {
	let (mut scope, mut area, _) = fixture(b"needle\n");
	three_files(&mut area);
	scope.contents.insert("b.md".into(), vec![b'x'; 70_000]);
	let input = FileSearch {
		query: "needle".into(),
		mode: SearchMode::Literal,
		scope: FileScope::Working,
		path: None,
		cursor: None,
		limit: Some(1),
	};
	let first = search(&mut scope, &area, input.clone()).await.unwrap();
	assert_eq!(first["matches"][0]["path"], "a.md", "{first}");
	assert_eq!(first["truncated"], true, "{first}");
	let mut found = vec!["a.md".to_owned()];
	let mut unavailable = 0;
	let mut cursor = first["next_cursor"].as_str().map(str::to_owned);
	while cursor.is_some() {
		let page = search(
			&mut scope,
			&area,
			FileSearch {
				cursor: cursor.take(),
				..input.clone()
			},
		)
		.await
		.unwrap();
		found.extend(
			page["matches"]
				.as_array()
				.unwrap()
				.iter()
				.map(|item| item["path"].as_str().unwrap().to_owned()),
		);
		unavailable += page["unavailable"].as_array().unwrap().len();
		cursor = page["next_cursor"].as_str().map(str::to_owned);
	}
	assert_eq!(found, ["a.md", "c.md"]);
	assert_eq!(unavailable, 1, "the long line is reported once");
}
#[tokio::test]
async fn unavailable_search_results_are_paged_within_the_byte_limit() {
	let (mut scope, mut area, _) = fixture(&vec![b'x'; 70_000]);
	let entries: Vec<_> = (0..400)
		.map(|index| reference_file(&format!("{index:03}.txt"), Uuid::new_v4()))
		.collect();
	area.manifest = json!(entries);
	let mut input = FileSearch {
		query: "needle".into(),
		mode: SearchMode::Literal,
		scope: FileScope::References,
		path: None,
		cursor: None,
		limit: None,
	};
	let budget = scope.limits().unwrap().search_bytes;
	let mut ids = BTreeSet::new();
	for _ in 0..8 {
		let page = search(&mut scope, &area, input.clone()).await.unwrap();
		assert!(page.to_string().len() <= budget);
		for item in page["unavailable"].as_array().unwrap() {
			assert_eq!(item["error"], "SEARCH_LINE_LIMIT");
			assert!(ids.insert(item["file_id"].as_str().unwrap().to_owned()));
		}
		input.cursor = page["next_cursor"].as_str().map(str::to_owned);
		if input.cursor.is_none() {
			break;
		}
	}
	assert_eq!(ids.len(), entries.len());
	assert!(input.cursor.is_none());
}

/// A Reference file of the Area's set, taken from Reference record `record`.
fn reference_file(path: &str, record: Uuid) -> FileEntry {
	FileEntry {
		file_id: Uuid::new_v4(),
		path: format!("references/{path}"),
		digest: "digest".into(),
		size: 7,
		media_type: "text/plain".into(),
		scope: FileScope::References,
		provenance: json!({"kind":"reference","id":record}),
	}
}
#[tokio::test]
async fn a_revoked_reference_file_is_neither_read_nor_searched() {
	let (mut scope, _, _) = invoke_fixture("file_read", json!({}));
	let (kept, gone) = (Uuid::new_v4(), Uuid::new_v4());
	let (kept_file, gone_file) = (
		reference_file("kept.md", kept),
		reference_file("gone.md", gone),
	);
	for file in [&kept_file, &gone_file] {
		scope
			.contents
			.insert(file.path.clone(), b"needle\n".to_vec());
	}
	let mut area = scope.area.clone().unwrap();
	area.manifest = json!([kept_file, gone_file]);
	scope.area = Some(area.clone());
	scope.revoked.insert(gone);

	let read_text = |file: &FileEntry| selection(file, Representation::Text, None, None);
	assert_eq!(
		read(&mut scope, &area, read_text(&kept_file))
			.await
			.unwrap()["content"],
		"needle\n"
	);
	for representation in [Representation::Text, Representation::Metadata] {
		let refused = read(
			&mut scope,
			&area,
			selection(&gone_file, representation, None, None),
		)
		.await
		.unwrap_err();
		assert!(
			matches!(refused.pod_fault(), Some(PodFault::ReferenceUnavailable { path }) if path.contains("gone.md")),
			"{refused}"
		);
	}

	let paths = |found: &Value| {
		found["matches"]
			.as_array()
			.unwrap()
			.iter()
			.map(|item| item["path"].as_str().unwrap().to_owned())
			.collect::<Vec<_>>()
	};
	let input = FileSearch {
		query: "needle".into(),
		mode: SearchMode::Literal,
		scope: FileScope::References,
		path: None,
		cursor: None,
		limit: None,
	};
	scope.reference_queries = 0;
	let found = search(&mut scope, &area, input.clone()).await.unwrap();
	assert_eq!(paths(&found), ["references/kept.md"], "{found}");
	assert_eq!(scope.reference_queries, 1, "one query for the whole set");
	let listed = search(
		&mut scope,
		&area,
		FileSearch {
			query: String::new(),
			mode: SearchMode::Path,
			..input
		},
	)
	.await
	.unwrap();
	assert_eq!(paths(&listed), ["references/kept.md"], "{listed}");
}
#[tokio::test]
async fn a_stored_read_uses_only_the_answer_to_its_own_query() {
	let (mut scope, run, file) = invoke_fixture("file_read", json!({}));
	let input = |max_bytes: usize| {
		json!({
			"file_id":file.file_id,
			"representation":"text",
			"max_bytes":max_bytes,
		})
	};
	let Invocation::Read(query) = crate::OutsideTx::test_root(async |outside| {
		super::invoke(&mut scope, &run, "file_read", input(4), "read").await
	})
	.await
	.unwrap() else {
		panic!("no stored byte is read under the Run's authority")
	};
	assert_eq!(scope.opens, 0);
	let answer = query.run(&mut scope).await.unwrap();
	let drawn = Some((query.key(), answer));

	scope.drawn = drawn.clone();
	let other = crate::OutsideTx::test_root(async |outside| {
		super::invoke(&mut scope, &run, "file_read", input(5), "read").await
	})
	.await
	.unwrap();
	assert!(
		matches!(other, Invocation::Read(_)),
		"another range is another query"
	);
	scope.drawn = drawn.clone();
	let Invocation::Complete(result) = crate::OutsideTx::test_root(async |outside| {
		super::invoke(&mut scope, &run, "file_read", input(4), "read").await
	})
	.await
	.unwrap() else {
		panic!("the answer was read")
	};
	assert_eq!(result.result["content"], "abcd");
	assert_eq!(scope.opens, 1);

	// A file revoked or changed since then is refused before the answer is used.
	let mut changed = file.clone();
	changed.digest = "changed".into();
	scope.area.as_mut().unwrap().manifest = json!([changed]);
	scope.references = vec![changed];
	scope.drawn = drawn;
	let changed = crate::OutsideTx::test_root(async |outside| {
		super::invoke(&mut scope, &run, "file_read", input(4), "read").await
	})
	.await
	.unwrap();
	assert!(matches!(changed, Invocation::Read(_)));
}
fn invoke_fixture(operation: &str, narrow: Value) -> (Scope, RunMetadata, FileEntry) {
	let (mut scope, area, mut file) = fixture(b"abcdefgh");
	let node = "aidash://local";
	let mut agent = crate::test_support::agent("agent");
	let mut binding = crate::test_support::binding("tool", node, &format!("aidash.{operation}"));
	binding["narrow"] = narrow;
	agent.config["bindings"] = json!([binding]);
	let tool = crate::test_support::entry(
		&format!("aidash.{operation}"),
		"tool",
		json!(aidash_domain::tool::providers::core_descriptor(node, operation).unwrap()),
	);
	scope.snapshot = Some(crate::test_support::resolve(
		node,
		&agent,
		false,
		vec![tool],
	));
	let run = RunMetadata {
		node: "brave-otter-k3m9q2xa".parse().unwrap(),
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		thread_id: area.thread_id,
		home_node: node.into(),
		agent_id: agent.id,
		agent_version: agent.version,
		phase: aidash_domain::RunPhase::Ready,
		control: aidash_domain::RunControl::Active,
		step: 0,
		revision: 1,
		observed_input_seq: 0,
		ledger_worker_ready: true,
		control_revision: 0,
		control_source: Default::default(),
		causes: Default::default(),
		lease_owner: None,
		updated_at: chrono::Utc::now(),
	};
	file.scope = FileScope::References;
	file.provenance = json!({"kind": "reference", "id": Uuid::new_v4()});
	scope.references = vec![file.clone()];
	scope.area = Some(area);
	(scope, run, file)
}

#[tokio::test]
async fn inspecting_another_task_cannot_restart_its_pod() {
	let (mut scope, run, _) = invoke_fixture("file_read", json!({}));
	let runtime = Arc::new(Runtime::default());
	runtime.file("report", b"saved");
	scope.pod = Some(context(runtime.clone()));
	let input = json!({"path":"report","task":Uuid::new_v4(),"representation":"metadata"});
	for refusal in [&runtime.stale, &runtime.unavailable] {
		*refusal.lock().unwrap() = 1;
		let result = match crate::OutsideTx::test_root(async |outside| {
			super::invoke(&mut scope, &run, "file_read", input.clone(), "read").await
		})
		.await
		{
			Ok(Invocation::Pod(call)) => crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
				|_| {},
				async |outside| {
					call.execute(outside, &run, &Claims(scope.cache_entry.clone()))
						.await
				},
			))
			.await
			.map(|_| ()),
			Ok(Invocation::Complete(_)) => Ok(()),
			Ok(Invocation::DrawPage | Invocation::Read(_)) => panic!("unexpected request"),
			Err(error) => Err(error),
		};
		assert!(
			matches!(&result, Err(Error::StaleTaskPodRead))
				&& result
					.as_ref()
					.unwrap_err()
					.to_string()
					.contains("STALE_TASK_POD_READ"),
			"{result:?}"
		);
	}
	assert_eq!(runtime.calls(), ["file_manifest", "file_manifest"]);
}

#[tokio::test]
async fn message_files_are_bounded_snapshots_of_scratch_paths() {
	let (mut scope, _run, file) = invoke_fixture("file_read", json!({}));
	let runtime = Arc::new(Runtime::default());
	runtime.file(&file.path, b"abcdefgh");
	scope.pod = Some(context(runtime.clone()));

	let files = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			snapshot_message_files(
				outside,
				scope.pod.clone().unwrap(),
				std::slice::from_ref(&file.path),
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(files.files[0].0.path, file.path);
	assert_eq!(files.files[0].0.size, 8);
	assert_eq!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| { files.part(outside, 0, 0).await }
		))
		.await
		.unwrap(),
		b"abcdefgh"
	);
	assert_eq!(runtime.calls(), ["file_manifest", "file_read", "file_read"]);
	assert_eq!(scope.opens, 0);

	assert!(matches!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				snapshot_message_files(outside, scope.pod.clone().unwrap(), &["missing.png".into()])
					.await
			}
		))
		.await,
		Err(error) if matches!(
			error.pod_fault(),
			Some(PodFault::Runner { answer: RunnerAnswer::FileNotFound, .. })
		)
	));
	// Neither a ninth file nor one over 8 MiB is refused (#1168 decision 12).
	assert_eq!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| {
				snapshot_message_files(outside, scope.pod.clone().unwrap(), &vec![file.path; 9])
					.await
			}
		))
		.await
		.unwrap()
		.files
		.len(),
		9
	);
	// A large file is named, not read: it is read part by part as it is sent.
	runtime.file("large.txt", &vec![0; 8 * 1024 * 1024 + 1]);
	let large = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			snapshot_message_files(outside, scope.pod.clone().unwrap(), &["large.txt".into()]).await
		},
	))
	.await
	.unwrap();
	assert_eq!(large.files[0].0.size, 8 * 1024 * 1024 + 1);
	let mut offset = 0;
	while offset < large.files[0].0.size {
		let part = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| large.part(outside, 0, offset).await,
		))
		.await
		.unwrap();
		assert!(part.len() <= crate::capabilities::pod::files::CHUNK_BYTES);
		offset += part.len() as u64;
	}
	assert_eq!(offset, 8 * 1024 * 1024 + 1);
	// A file that changed size since it was named is refused.
	runtime.file("large.txt", b"short");
	assert!(matches!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(|_| {}, async |outside| {
			large.part(outside, 0, 0).await
		}))
		.await,
		Err(Error::Conflict(code)) if code == "FILE_CHANGED"
	));
}

#[tokio::test]
async fn an_agent_attachment_takes_the_type_of_a_generated_html_file() {
	let (mut scope, _run, _) = invoke_fixture("file_read", json!({}));
	let runtime = Arc::new(Runtime::default());
	runtime.file("index.html", b"abcdefgh");
	scope.pod = Some(context(runtime));

	let attachments = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			snapshot_message_files(outside, scope.pod.clone().unwrap(), &["index.html".into()])
				.await
		},
	))
	.await
	.unwrap();

	assert_eq!(attachments.files[0].0.media_type, "text/html");
	assert_eq!(
		crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
			|_| {},
			async |outside| { attachments.part(outside, 0, 0).await }
		))
		.await
		.unwrap(),
		b"abcdefgh"
	);
}

#[tokio::test]
async fn committed_message_replay_never_reopens_a_changed_or_deleted_file() {
	let (mut scope, run, file) = invoke_fixture("file_read", json!({}));
	let runtime = Arc::new(Runtime::default());
	runtime.file(&file.path, b"abcdefgh");
	scope.pod = Some(context(runtime.clone()));
	let key = Uuid::new_v4();
	let digest = "original request";
	let paths = vec![file.path];
	let pod = prepare_message_files_once(&mut scope, &run, key, digest, false)
		.await
		.unwrap()
		.unwrap();
	let first = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| snapshot_message_files(outside, pod, &paths).await,
	))
	.await
	.unwrap();
	assert_eq!(first.files[0].0.size, 8);
	scope
		.cache(key, digest, &json!({"sent":true}))
		.await
		.unwrap();

	runtime.file(&paths[0], b"changed");
	assert!(
		prepare_message_files_once(&mut scope, &run, key, digest, false)
			.await
			.unwrap()
			.is_none()
	);
	scope.cache_entry = RequestRow::default();
	assert!(
		prepare_message_files_once(&mut scope, &run, key, digest, true)
			.await
			.unwrap()
			.is_none()
	);
	assert_eq!(runtime.calls(), ["file_manifest", "file_read"]);
}

#[rstest::rstest]
#[case("outbound_get", json!({"allowed_hosts":["example.com"]}), json!({"url":"https://outside.example/data"}))]
#[case("file_read", json!({"scope":{"representation":["text"]}}), json!({"representation":"model_input"}))]
#[case("file_read", json!({"limits":{"max_bytes":3}}), json!({"max_bytes":4}))]
#[tokio::test]
async fn direct_invocations_reject_inputs_outside_admitted_binding_before_effects(
	#[case] operation: &str,
	#[case] narrow: Value,
	#[case] input: Value,
) {
	let (mut scope, run, _) = invoke_fixture(operation, narrow);
	scope.area = None;
	assert!(matches!(
		invoke(&mut scope, &run, operation, input, "request").await,
		Err(Error::Domain(aidash_domain::Error::Invalid(_)))
	));
	assert_eq!(scope.opens, 0);
	assert!(scope.cache_entry.lock().unwrap().is_none());
}
#[tokio::test]
async fn direct_file_read_applies_the_admitted_limit_when_input_omits_it() {
	let (mut scope, run, file) = invoke_fixture("file_read", json!({"limits":{"max_bytes":3}}));
	let result = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"file_id":file.file_id,"representation":"text","expected_digest":file.digest}),
		"request",
	)
	.await
	.unwrap();
	assert_eq!(result.result["content"], "abc");
	assert_eq!(result.result["next_offset"], 3);
	assert_eq!(scope.opens, 1);
}

#[rstest::rstest]
#[case::read("file_read")]
#[case::search("file_search")]
#[tokio::test]
async fn area_state_does_not_gate_reference_reads(#[case] operation: &str) {
	let (mut scope, run, file) = invoke_fixture(operation, json!({}));
	let input = if operation == "file_read" {
		json!({"file_id":file.file_id,"representation":"text","expected_digest":file.digest})
	} else {
		json!({"query":"abc","mode":"literal","scope":"references"})
	};
	for state in ["running", "uncertain"] {
		scope.area.as_mut().unwrap().state = state.into();
		let result = invoke(&mut scope, &run, operation, input.clone(), "request")
			.await
			.unwrap();
		assert_eq!(result.status, "completed");
	}
	assert_eq!(scope.opens, 2);
}

#[tokio::test]
async fn reference_reads_reject_old_area_selectors() {
	let (mut scope, run, file) = invoke_fixture("file_read", json!({}));
	for field in ["thread_id", "area_id"] {
		let mut input = json!({"file_id":file.file_id,"representation":"text"});
		input[field] = json!(Uuid::new_v4());
		assert!(matches!(
			invoke(&mut scope, &run, "file_read", input, "request").await,
			Err(error) if matches!(error.pod_fault(), Some(PodFault::InputUnreadable { .. }))
		));
	}
	assert_eq!(scope.opens, 0);
}

#[rstest::rstest]
#[case("shell", "catalog")]
#[case("shell", "installation")]
#[case("shell", "digest")]
#[case("outbound_get", "catalog")]
#[case("outbound_get", "installation")]
#[case("outbound_get", "digest")]
#[tokio::test]
async fn direct_invocations_recheck_the_bound_definition_before_any_effect(
	#[case] operation: &str,
	#[case] withdrawal: &str,
) {
	let (mut scope, run, _) = invoke_fixture(operation, json!({}));
	let id = scope
		.binding_snapshot()
		.unwrap()
		.operation(operation)
		.unwrap()
		.identity
		.id
		.clone();
	match withdrawal {
		"catalog" => scope.deny_entry = Some(id),
		"installation" => scope.deny_pinned = Some(id),
		"digest" => scope.changed = Some(id),
		_ => unreachable!(),
	}
	scope.area = None;
	let result = invoke(&mut scope, &run, operation, json!({}), "request").await;
	if withdrawal == "digest" {
		assert!(
			matches!(result, Err(error) if error.pod_fault() == Some(&PodFault::BindingChanged))
		);
	} else {
		assert!(matches!(result, Err(Error::ForbiddenBecause(_))));
	}
	assert_eq!(scope.opens, 0);
	assert!(scope.cache_entry.lock().unwrap().is_none());
}

#[tokio::test]
async fn polling_preserves_the_runner_error_message_in_the_tool_result() {
	let (mut scope, run, _) = invoke_fixture("shell_poll", json!({}));
	scope.area.as_mut().unwrap().state = "running".into();
	scope.control_result = Some(json!({"status":"uncertain","error":{
		"code":"OUTPUT_LOST","message":"File changes were not saved."}}));
	let response = invoke(
		&mut scope,
		&run,
		"shell_poll",
		json!({"operation_id":Uuid::new_v4()}),
		"poll",
	)
	.await
	.unwrap();
	assert_eq!(response.status, "uncertain");
	assert_eq!(
		response.result["error"]["message"],
		"File changes were not saved."
	);
}

#[test]
fn a_working_area_read_in_the_new_schema_reaches_the_strict_legacy_shape() {
	let file = Uuid::new_v4();
	let read = legacy_input(
		"file_read",
		json!({"file_id": file, "path": null, "area_id": null}),
	);
	let parsed: aidash_domain::capabilities::files::FileRead =
		serde_json::from_value(read).unwrap();
	assert_eq!(parsed.file_id, file);
	assert!(matches!(
		parsed.representation,
		aidash_domain::capabilities::files::Representation::Text
	));
	let search = legacy_input(
		"file_search",
		json!({"query": "x", "mode": "literal", "scope": "working", "glob": null}),
	);
	serde_json::from_value::<aidash_domain::capabilities::files::FileSearch>(search).unwrap();
}

fn reference_document(path: &str, text: &str) -> FileEntry {
	FileEntry {
		file_id: aidash_domain::registry::knowledge::delivery::file_id("source", "1.0.0", 0),
		path: path.into(),
		digest: aidash_domain::semantic::indexing::content_digest_bytes(text.as_bytes()),
		size: text.len() as u64,
		media_type: "text/plain; charset=utf-8".into(),
		scope: FileScope::ReferenceDocuments,
		provenance: json!({"kind":"reference_document","source":{"id":"source","version":"1.0.0"},"index":0}),
	}
}

#[tokio::test]
async fn a_reference_document_is_read_in_ranges_by_its_file_id() {
	let (mut scope, run, _) = invoke_fixture("file_read", json!({}));
	let document = reference_document("Strategy.pdf", "page one\x0cpage two");
	scope
		.contents
		.insert(document.path.clone(), b"page one\x0cpage two".to_vec());
	scope.documents = vec![document.clone()];
	let result = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"scope":"reference_documents","file_id":document.file_id,"representation":"text","max_bytes":8}),
		"request",
	)
	.await
	.unwrap();
	assert_eq!(result.result["content"], "page one");
	assert_eq!(result.result["next_offset"], 8);
	assert_eq!(result.result["truncated"], true);
	assert_eq!(scope.document_ranges, [(document.file_id, 0, 8)]);
	// Reading never opens the whole text.
	assert_eq!(scope.opens, 0);
	let unknown = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"scope":"reference_documents","file_id":Uuid::new_v4(),"representation":"text"}),
		"request",
	)
	.await;
	assert!(
		matches!(&unknown, Err(error) if error.pod_fault() == Some(&PodFault::FileUnavailable)),
		"{unknown:?}"
	);
}

#[tokio::test]
async fn a_reference_file_id_is_not_a_reference_document() {
	let (mut scope, run, file) = invoke_fixture("file_read", json!({}));
	let result = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"scope":"reference_documents","file_id":file.file_id,"representation":"text"}),
		"request",
	)
	.await;
	assert!(
		matches!(&result, Err(error) if error.pod_fault() == Some(&PodFault::FileUnavailable)),
		"{result:?}"
	);
}

#[tokio::test]
async fn a_reference_document_page_image_names_one_page_of_an_unchanged_document() {
	// Arrange
	let (mut scope, run, _) = invoke_fixture("file_read", json!({}));
	let document = reference_document("scan.pdf", "");
	scope.documents = vec![document.clone()];
	// Act: no page, then a document that changed since it was listed.
	let pageless = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"scope":"reference_documents","file_id":document.file_id,"representation":"page_image"}),
		"request",
	)
	.await;
	let changed = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"scope":"reference_documents","file_id":document.file_id,"representation":"page_image","page":2,"expected_digest":"0".repeat(64)}),
		"request",
	)
	.await;
	// Assert: both are refused before anything is drawn.
	assert!(
		matches!(&pageless, Err(Error::Domain(aidash_domain::Error::Invalid(message))) if message.starts_with("PAGE_REQUIRED")),
		"{pageless:?}"
	);
	assert!(
		matches!(&changed, Err(error) if error.pod_fault() == Some(&PodFault::FileChanged)),
		"{changed:?}"
	);
	assert!(scope.document_ranges.is_empty());
}

#[tokio::test]
async fn a_reference_document_page_names_its_agent_version_and_original() {
	// Arrange
	let (mut scope, run, _) = invoke_fixture("file_read", json!({}));
	let document = reference_document("scan.pdf", "");
	scope.documents = vec![document.clone()];
	scope.rendered = Some(Vec::new());
	// The Run's pinned model reads PNG pages.
	let now = chrono::Utc::now();
	for saved in &mut scope.snapshot.as_mut().unwrap().definitions {
		if saved.definition.kind == "model" {
			let mut model = saved.definition.clone();
			model.config["modalities"] = json!(["text", "image"]);
			model.config["media_routes"] = json!([{
				"tag": "fixture/png", "formats": ["image/png"], "source": "fixture",
				"verified_at": now, "expires_at": now + chrono::Duration::hours(1)
			}]);
			*saved = aidash_domain::registry::bindings::ResolvedDefinition::new(
				saved.identity.clone(),
				model,
			)
			.unwrap();
		}
	}
	// Act
	let result = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"scope":"reference_documents","file_id":document.file_id,"representation":"page_image","page":4}),
		"request",
	)
	.await
	.unwrap();
	// Assert: the inference checks both before it sends the page (#1168).
	assert_eq!(scope.rendered, Some(vec![(document.file_id, 4)]));
	let selection = &result.result["selection"];
	assert_eq!(selection["page"], 4);
	assert_eq!(selection["source_digest"], "b".repeat(64));
	assert_eq!(
		selection["origin"]["source"],
		json!({"agent_id": run.agent_id, "agent_version": run.agent_version})
	);
	assert_eq!(result.result["page_count"], 9);
	use aidash_domain::{media::MediaSourceRef, tool::ToolBehavior};
	let checked=ToolBehavior::checked_page_image(&json!({"scope":"reference_documents","file_id":document.file_id,"representation":"page_image","page":4}),&result.result).unwrap();
	assert!(matches!(
		checked.origin.source_ref(),
		MediaSourceRef::ReferenceDocument { .. }
	));
	let file = reference_file("book.pdf", Uuid::new_v4());
	scope.references = vec![file.clone()];
	let args = json!({"file_id":file.file_id,"representation":"page_image","page":2});
	let result = invoke(&mut scope, &run, "file_read", args.clone(), "reference")
		.await
		.unwrap();
	let selection = ToolBehavior::checked_page_image(&args, &result.result).unwrap();
	assert_eq!(
		selection.origin.source_ref(),
		MediaSourceRef::Reference { path: file.path }
	);
}

#[tokio::test]
async fn a_text_only_model_gets_page_text_without_an_image_selection() {
	let (mut scope, run, _) = invoke_fixture("file_read", json!({}));
	let document = reference_document("budget.docx", "Revenue, Expenses");
	scope.documents = vec![document.clone()];
	scope.rendered = Some(Vec::new());
	let result = invoke(
        &mut scope, &run, "file_read",
        json!({"scope":"reference_documents","file_id":document.file_id,"representation":"page_image","page":2}),
        "request",
    ).await.unwrap();
	assert_eq!(result.result["text"], "Revenue, Expenses");
	assert_eq!(result.result["visual_details_verified"], false);
	assert!(result.result["selection"].is_null());
}

#[tokio::test]
async fn a_reference_document_is_never_model_input() {
	let (mut scope, run, _) = invoke_fixture("file_read", json!({}));
	let document = reference_document("chart.pdf", "text");
	scope.documents = vec![document.clone()];
	let result = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"scope":"reference_documents","file_id":document.file_id,"representation":"model_input","expected_digest":document.digest}),
		"request",
	)
	.await;
	assert!(
		matches!(&result, Err(error) if error.pod_fault() == Some(&PodFault::ReferenceDocumentAsModelInput)),
		"{result:?}"
	);
}

#[tokio::test]
async fn reference_documents_are_searched_and_listed_by_name() {
	let (mut scope, run, _) = invoke_fixture("file_search", json!({}));
	let document = reference_document("Strategy.pdf", "intro\nthe needle is here\n");
	scope.contents.insert(
		document.path.clone(),
		b"intro\nthe needle is here\n".to_vec(),
	);
	scope.documents = vec![document.clone()];
	let found = invoke(
		&mut scope,
		&run,
		"file_search",
		json!({"query":"needle","mode":"literal","scope":"reference_documents"}),
		"request",
	)
	.await
	.unwrap();
	assert_eq!(
		found.result["matches"][0]["file_id"],
		json!(document.file_id)
	);
	assert_eq!(found.result["matches"][0]["location"]["line"], 2);
	let listed = invoke(
		&mut scope,
		&run,
		"file_search",
		json!({"query":"","mode":"path","scope":"reference_documents"}),
		"request",
	)
	.await
	.unwrap();
	assert_eq!(listed.result["matches"][0]["path"], "Strategy.pdf");
	assert_eq!(scope.reference_queries, 0);
}

/// Preserve the observed offsets, limits, nulls and selectors. All file contents,
/// paths and search strings in this fixture are synthetic.
#[tokio::test]
async fn rejected_file_arguments_get_a_page_or_an_actionable_scope_refusal() {
	let runtime = Arc::new(Runtime::default());
	let (mut reads, read_run, _) = invoke_fixture("file_read", json!({}));
	let (mut searches, search_run, _) = invoke_fixture("file_search", json!({}));
	for line in include_str!("tests/file-argument-cases.jsonl").lines() {
		let row: Value = serde_json::from_str(line).unwrap();
		let name = row["tool"].as_str().unwrap();
		let input = &row["input"];
		let (scope, run) = if name == "file_read" {
			(&mut reads, &read_run)
		} else {
			(&mut searches, &search_run)
		};
		let offset = input["offset"].as_u64().unwrap_or(0) as usize;
		let mid_character = row["code"] == "REPRESENTATION_UNAVAILABLE_OR_INVALID_UTF8_OFFSET";
		let mut bytes = vec![b'x'; if mid_character { offset - 1 } else { 20 }];
		if mid_character {
			bytes.extend_from_slice("界".as_bytes());
		}
		runtime.file("sample.txt", &bytes);
		scope.pod = Some(context(runtime.clone()));
		let reply = crate::OutsideTx::test_root(async |outside| {
			super::invoke(scope, run, name, input.clone(), "test").await
		})
		.await;
		if input["scope"] == "working" {
			assert!(
				matches!(reply, Err(error) if error.pod_fault() == Some(&PodFault::UnsupportedSearchScope))
			);
			continue;
		}
		let Invocation::Pod(call) = reply.unwrap() else {
			panic!("expected a Scratch Space request")
		};
		let page = crate::OutsideTx::test_root(async |outside| {
			call.execute(outside, run, &Claims(scope.cache_entry.clone()))
				.await
				.unwrap()
				.settle(scope, run, name, "test")
				.await
		})
		.await
		.unwrap()
		.result;
		if mid_character {
			assert_eq!(page["content"], "界");
			assert_eq!(page["input_correction"]["used"], offset - 1);
		} else if input["representation"] == "metadata" {
			assert_eq!(page["metadata"]["size"], bytes.len());
			assert_eq!(
				page["input_correction"]["ignored"]["max_bytes"],
				input["max_bytes"]
			);
		} else if name == "file_read" && offset > 0 {
			assert_eq!(page["content"], "");
			assert_eq!(page["input_correction"]["used"], bytes.len());
		} else if name == "file_read" {
			assert_eq!(page["next_offset"], 16);
			assert_eq!(page["content"], "xxxxxxxxxxxxxxxx");
		} else {
			assert!(page["matches"].is_array());
		}
	}
}

/// An Agent bound to `file_read` and to the Thread read, narrowed by `thread_read`,
/// that lets it select a Thread Attachment.
fn attachment_fixture(thread_read: Value) -> (Scope, RunMetadata) {
	let (mut scope, mut run, _) = invoke_fixture("file_read", json!({}));
	let node = "aidash://local";
	let operations = ["file_read", "thread_read"];
	let mut agent = crate::test_support::agent("agent");
	let mut bindings = operations.map(|operation| {
		crate::test_support::binding("tool", node, &format!("aidash.{operation}"))
	});
	bindings[1]["narrow"] = thread_read;
	agent.config["bindings"] = json!(bindings);
	let tools = operations
		.iter()
		.map(|operation| {
			crate::test_support::entry(
				&format!("aidash.{operation}"),
				"tool",
				json!(aidash_domain::tool::providers::core_descriptor(node, operation).unwrap()),
			)
		})
		.collect();
	scope.snapshot = Some(crate::test_support::resolve(node, &agent, false, tools));
	run.agent_id = agent.id;
	run.agent_version = agent.version;
	(scope, run)
}

#[tokio::test]
async fn an_attachment_is_not_selected_without_a_thread_attachment_read() {
	// Every Agent has `thread_read`; this one may read messages only.
	let (mut scope, run) = attachment_fixture(json!({"scope":{"kind":["message"]}}));
	let result = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"attachment_id":Uuid::new_v4(),"representation":"page_image","page":1}),
		"request",
	)
	.await;
	assert!(
		matches!(
			result,
			Err(Error::ForbiddenBecause(ForbiddenReason::NotGranted))
		),
		"{result:?}"
	);
}

#[rstest::rstest]
#[case::with_another_selector(
	json!({"file_id":Uuid::new_v4(),"representation":"page_image","page":1}),
	PodFault::AttachmentSelectorNotAlone
)]
#[case::as_text(
	json!({"representation":"text"}),
	PodFault::AttachmentNeedsPageImage
)]
#[tokio::test]
async fn an_attachment_is_opened_only_as_one_page_image(
	#[case] mut input: Value,
	#[case] refusal: PodFault,
) {
	let (mut scope, run) = attachment_fixture(json!({}));
	input["attachment_id"] = json!(Uuid::new_v4());
	let result = invoke(&mut scope, &run, "file_read", input, "request").await;
	assert!(
		matches!(&result, Err(error) if error.pod_fault() == Some(&refusal)),
		"{result:?}"
	);
}

/// A Scratch read is prepared against a Pod context built while placing, which
/// carries the Tenant's Task capacity, and settled against one rebuilt without
/// placing, which does not. The read is the same Pod's, so it settles (#1483).
#[tokio::test]
async fn a_scratch_read_settles_when_only_the_placement_input_differs() {
	let runtime = Arc::new(Runtime::default());
	runtime.file("shared/drive/book.pdf", b"%PDF-1.7");
	let (mut scope, run, _) = invoke_fixture("file_read", json!({}));
	let mut placed = context(runtime.clone());
	placed.settings.task_capacity = Some(placed.settings.capacity());
	scope.pod = Some(placed);
	let Invocation::Pod(call) = crate::OutsideTx::test_root(async |outside| {
		super::invoke(
			&mut scope,
			&run,
			"file_read",
			json!({"path":"shared/drive/book.pdf","representation":"metadata"}),
			"test",
		)
		.await
	})
	.await
	.unwrap() else {
		panic!("expected a Scratch Space request")
	};
	let completed = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			call.execute(outside, &run, &Claims(scope.cache_entry.clone()))
				.await
		},
	))
	.await
	.unwrap();
	scope.pod = Some(context(runtime));
	let page = crate::OutsideTx::test_root(async |outside| {
		completed
			.settle(&mut scope, &run, "file_read", "test")
			.await
	})
	.await
	.unwrap()
	.result;
	assert_eq!(page["metadata"]["size"], 8);
}

async fn completed_scratch_call(
	name: &str,
	input: Value,
) -> (Scope, RunMetadata, CompletedPodFile) {
	let runtime = Arc::new(Runtime::default());
	runtime.file("notes.md", b"notes");
	let (mut scope, run, _) = invoke_fixture(name, json!({}));
	scope.pod = Some(context(runtime));
	let Invocation::Pod(call) = crate::OutsideTx::test_root(async |outside| {
		super::invoke(&mut scope, &run, name, input, "test").await
	})
	.await
	.unwrap() else {
		panic!("expected a Scratch Space request")
	};
	let completed = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			call.execute(outside, &run, &Claims(scope.cache_entry.clone()))
				.await
		},
	))
	.await
	.unwrap();
	(scope, run, completed)
}

#[tokio::test]
async fn a_scratch_read_names_what_moved_before_settlement() {
	let (mut scope, run, completed) =
		completed_scratch_call("file_read", json!({"path":"notes.md"})).await;
	scope.pod.as_mut().unwrap().settings.memory_bytes += 1;
	let refused = crate::OutsideTx::test_root(async |outside| {
		completed
			.settle(&mut scope, &run, "file_read", "test")
			.await
	})
	.await
	.expect_err("a moved Pod is refused");
	assert_eq!(
		refused.pod_fault(),
		Some(&PodFault::ScratchContextChanged {
			moved: Moved::PodSettings,
			tool: "file_read".into(),
		})
	);
}

#[rstest::rstest]
#[case::policy_changed(1, "scratch_context_changed")]
#[case::access_denied(0, "scratch_access_denied")]
#[tokio::test]
async fn a_scratch_read_distinguishes_policy_changes_from_denials(
	#[case] revision: i64,
	#[case] code: &str,
) {
	let (mut scope, run, completed) =
		completed_scratch_call("file_read", json!({"path":"notes.md"})).await;
	scope.policy_revision = revision;
	scope.deny_pod = true;
	let refused = crate::OutsideTx::test_root(async |outside| {
		completed
			.settle(&mut scope, &run, "file_read", "test")
			.await
	})
	.await
	.expect_err("access was withdrawn");
	let found = match &refused {
		Error::ScratchAccessDenied(_) => "scratch_access_denied",
		error => match error.pod_fault() {
			Some(PodFault::ScratchContextChanged {
				moved: Moved::TenantPolicy,
				..
			}) => "scratch_context_changed",
			_ => "other",
		},
	};
	assert_eq!(found, code, "{refused:?}");
}

#[rstest::rstest]
#[case::working_area(false)]
#[case::tenant_policy(true)]
#[tokio::test]
async fn a_scratch_patch_warns_that_the_write_may_have_happened(#[case] policy_moved: bool) {
	let (mut scope, run, completed) = completed_scratch_call(
		"apply_patch",
		json!({
			"idempotency_key":Uuid::new_v4(),
			"patch":"*** Begin Patch\n*** Add File: a.txt\n+changed\n*** End Patch",
		}),
	)
	.await;
	if policy_moved {
		scope.policy_revision += 1;
	} else {
		scope.area.as_mut().unwrap().epoch += 1;
	}
	let envelope = crate::OutsideTx::test_root(async |outside| {
		completed
			.settle(&mut scope, &run, "apply_patch", "test")
			.await
	})
	.await
	.expect("a sent patch is answered with a receipt");
	// The patch was sent, so the recheck cannot answer that nothing ran.
	assert_eq!(envelope.status, "uncertain", "{}", envelope.result);
	assert!(
		matches!(
			serde_json::from_value(envelope.result["refusal"].clone()),
			Ok(ReceiptRefusal::Pod(PodCause::Ended(
				PodEnd::ResultWithheld { .. }
			)))
		),
		"{}",
		envelope.result
	);
}

/// The reply of a sent patch was lost and the Runner holds no receipt (#2188).
/// The same claim is sent again as an application: the helper's lock and receipt
/// make a late first request harmless.
#[tokio::test]
async fn a_retried_patch_applies_again_under_the_same_claim() {
	let runtime = Arc::new(Runtime::default());
	let (mut scope, run, _) = invoke_fixture("apply_patch", json!({}));
	scope.pod = Some(context(runtime.clone()));
	let input = json!({
		"idempotency_key": Uuid::new_v4(),
		"patch": "*** Begin Patch\n*** Add File: a.txt\n+changed\n*** End Patch",
	});
	for _ in 0..2 {
		let Invocation::Pod(call) =
			super::invoke(&mut scope, &run, "apply_patch", input.clone(), "test")
				.await
				.unwrap()
		else {
			panic!("expected Pod file operation");
		};
		// Neither call is settled, so the claim stays pending.
		run_outside(call, &run, &scope.cache_entry).await.unwrap();
	}
	let requests = runtime.patches.lock().unwrap();
	assert_eq!(requests[1].claim_id, requests[0].claim_id);
	assert!(requests[0].apply && requests[1].apply);
	assert_eq!(requests[0].claim_uid, "volume-1");
	assert_eq!(requests[1].claim_uid, "volume-1");
}

/// Two dispatches of one key, both planned before either recorded a volume. The one that
/// finds the other's volume cannot know that nothing ran (#2199).
#[tokio::test]
async fn a_dispatch_that_finds_a_recorded_volume_counts_the_patch_as_sent() {
	let runtime = Arc::new(Runtime::default());
	let (mut scope, run, _) = invoke_fixture("apply_patch", json!({}));
	scope.pod = Some(context(runtime.clone()));
	let input = json!({
		"idempotency_key": Uuid::new_v4(),
		"patch": "*** Begin Patch\n*** Add File: a.txt\n+changed\n*** End Patch",
	});
	let mut calls = Vec::new();
	for _ in 0..2 {
		let Invocation::Pod(call) =
			super::invoke(&mut scope, &run, "apply_patch", input.clone(), "test")
				.await
				.unwrap()
		else {
			panic!("expected Pod file operation");
		};
		calls.push(call);
	}
	let second = calls.pop().expect("two calls");
	let first = calls.pop().expect("two calls");
	run_outside(first, &run, &scope.cache_entry).await.unwrap();
	// The volume is wiped between the two sends.
	*runtime.patch_refusal.lock().unwrap() = Some("layer_gone");
	let completed = run_outside(second, &run, &scope.cache_entry)
		.await
		.expect("the first dispatch may have applied, so this is not a refusal");
	assert_eq!(
		unsettled(&completed),
		Some(&PodEnd::VolumeChangedAfterPatch)
	);
}

/// The retry names the volume the patch was first sent to, not the one the
/// Scratch Space holds now, so the Runner can refuse it (#2188).
#[tokio::test]
async fn a_retried_patch_names_the_volume_it_was_sent_to() {
	let runtime = Arc::new(Runtime::default());
	*runtime.patch_refusal.lock().unwrap() = Some("layer_gone");
	let (mut scope, run, _) = invoke_fixture("apply_patch", json!({}));
	scope.pod = Some(context(runtime.clone()));
	let key = Uuid::new_v4();
	let patch = "*** Begin Patch\n*** Add File: a.txt\n+changed\n*** End Patch";
	let digest = aidash_domain::registry::rules::digest(&json!(["scratch_patch", run.id, patch]));
	let pending = PendingPatch {
		claim: Uuid::new_v4(),
		volume: Some(VolumeIdentity {
			claim_uid: "volume-0".into(),
			clears: 0,
		}),
	};
	*scope.cache_entry.lock().unwrap() = Some((key, digest, pending.row()));
	let Invocation::Pod(call) = super::invoke(
		&mut scope,
		&run,
		"apply_patch",
		json!({"idempotency_key": key, "patch": patch}),
		"test",
	)
	.await
	.unwrap() else {
		panic!("expected Pod file operation");
	};
	let completed = run_outside(call, &run, &scope.cache_entry)
		.await
		.expect("a sent patch is answered with a receipt");
	assert_eq!(
		unsettled(&completed),
		Some(&PodEnd::VolumeChangedAfterPatch)
	);
	assert_eq!(runtime.patches.lock().unwrap()[0].claim_uid, "volume-0");
}

/// What the Runner can no longer tell goes to the Agent, never into an Outage
/// Wait (#2188).
#[rstest::rstest]
#[case::no_receipt("patch_receipt_unavailable", Ok(PodEnd::PatchReceiptMissing))]
#[case::helper_stopped_midway("patch_receipt_incomplete", Ok(PodEnd::PatchPartlyApplied))]
#[case::volume_changed("layer_gone", Err(PodFault::VolumeChangedBeforePatch))]
#[tokio::test]
async fn an_unanswerable_patch_is_returned_to_the_agent(
	#[case] code: &'static str,
	#[case] expected: std::result::Result<PodEnd, PodFault>,
) {
	let runtime = Arc::new(Runtime::default());
	*runtime.patch_refusal.lock().unwrap() = Some(code);
	let (mut scope, run, _) = invoke_fixture("apply_patch", json!({}));
	scope.pod = Some(context(runtime.clone()));
	let Invocation::Pod(call) = super::invoke(
		&mut scope,
		&run,
		"apply_patch",
		json!({
			"idempotency_key": Uuid::new_v4(),
			"patch": "*** Begin Patch\n*** Add File: a.txt\n+changed\n*** End Patch",
		}),
		"test",
	)
	.await
	.unwrap() else {
		panic!("expected Pod file operation");
	};
	match (run_outside(call, &run, &scope.cache_entry).await, expected) {
		(Ok(completed), Ok(end)) => assert_eq!(unsettled(&completed), Some(&end)),
		(Err(refused), Err(fault)) => assert_eq!(refused.pod_fault(), Some(&fault)),
		(_, expected) => panic!("expected {expected:?}"),
	}
}

#[tokio::test]
async fn a_scratch_read_names_a_nonlocal_binding() {
	let (mut scope, run, _) = invoke_fixture("file_read", json!({}));
	scope.local_node = "aidash://other";
	let refused = invoke(
		&mut scope,
		&run,
		"file_read",
		json!({"path":"notes.md"}),
		"test",
	)
	.await
	.expect_err("a nonlocal Binding is refused");
	assert!(
		refused
			.to_string()
			.starts_with("SCRATCH_ACCESS_DENIED: the Binding"),
		"{refused:?}"
	);
}

#[tokio::test]
async fn apply_patch_defers_writes_during_storage_hold_but_allows_deletes_and_reads() {
	let runtime = Arc::new(Runtime::default());
	runtime.file("notes.md", b"notes");
	let (mut scope, run, _) = invoke_fixture("apply_patch", json!({}));
	scope.pod = Some(context(runtime.clone()));
	scope.storage_write_hold = Some(crate::CapacityPending {
		reason: "node storage pressure".into(),
		waited_seconds: 120,
	});

	let write_key = Uuid::new_v4();
	let deferred = crate::OutsideTx::test_root(async |outside| {
		super::invoke(
			&mut scope,
			&run,
			"apply_patch",
			json!({
				"idempotency_key": write_key,
				"patch": "*** Begin Patch\n*** Add File: a.txt\n+changed\n*** End Patch",
			}),
			"test",
		)
		.await
	})
	.await;
	assert!(matches!(
		&deferred,
		Err(Error::TaskPodCapacityPending(pending))
			if pending.reason == "node storage pressure" && pending.waited_seconds == 120
	));
	assert!(
		scope.cache_entry.lock().unwrap().is_none(),
		"held write must not reserve an idempotency claim"
	);

	let mixed = crate::OutsideTx::test_root(async |outside| super::invoke(
		&mut scope,
		&run,
		"apply_patch",
		json!({
			"idempotency_key": Uuid::new_v4(),
			"patch": "*** Begin Patch\n*** Delete File: notes.md\n*** Add File: sneaked.txt\n+hi\n*** End Patch",
		}),
		"test",
	)
	.await).await;
	assert!(matches!(mixed, Err(Error::TaskPodCapacityPending(_))));

	let delete_ok = crate::OutsideTx::test_root(async |outside| {
		super::invoke(
			&mut scope,
			&run,
			"apply_patch",
			json!({
				"idempotency_key": Uuid::new_v4(),
				"patch": "*** Begin Patch\n*** Delete File: notes.md\n*** End Patch",
			}),
			"test",
		)
		.await
	})
	.await
	.expect("delete-only apply_patch must proceed during storage write hold");
	let Invocation::Pod(call) = delete_ok else {
		panic!("expected Pod file operation");
	};
	let completed = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			call.execute(outside, &run, &Claims(scope.cache_entry.clone()))
				.await
		},
	))
	.await
	.unwrap();
	let settled = crate::OutsideTx::test_root(async |outside| {
		completed
			.settle(&mut scope, &run, "apply_patch", "test")
			.await
	})
	.await
	.unwrap();
	assert!(settled.result["changed"].as_array().is_some());
	assert_eq!(
		scope.cache_entry.lock().unwrap().as_ref().unwrap().2,
		settled.result
	);
	{
		let requests = runtime.patches.lock().unwrap();
		assert_eq!(requests.len(), 1);
		assert!(requests[0].apply && requests[0].delete_only);
	}

	// Receipt recovery for an already-claimed patch proceeds during hold.
	let pending_key = Uuid::new_v4();
	let pending_patch = "*** Begin Patch\n*** Add File: in_flight.txt\n+ok\n*** End Patch";
	let pending_digest =
		aidash_domain::registry::rules::digest(&json!(["scratch_patch", run.id, pending_patch]));
	let pending_claim = Uuid::new_v4();
	let pending = PendingPatch {
		claim: pending_claim,
		volume: Some(VolumeIdentity {
			claim_uid: "volume-1".into(),
			clears: 0,
		}),
	};
	*scope.cache_entry.lock().unwrap() = Some((pending_key, pending_digest, pending.row()));
	let recovered = crate::OutsideTx::test_root(async |outside| {
		super::invoke(
			&mut scope,
			&run,
			"apply_patch",
			json!({
				"idempotency_key": pending_key,
				"patch": pending_patch,
			}),
			"test",
		)
		.await
	})
	.await
	.expect("in-flight patch receipt harvest must not be blocked by storage hold");
	let Invocation::Pod(recovery) = recovered else {
		panic!("expected receipt recovery from the Runner");
	};
	crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			recovery
				.execute(outside, &run, &Claims(scope.cache_entry.clone()))
				.await
		},
	))
	.await
	.unwrap();
	{
		let requests = runtime.patches.lock().unwrap();
		assert_eq!(requests.len(), 2);
		assert_eq!(requests[1].claim_id, pending_claim);
		assert!(!requests[1].apply);
	}
	*runtime.patch_refusal.lock().unwrap() = Some("patch_receipt_unavailable");
	let Invocation::Pod(unapplied) = super::invoke(
		&mut scope,
		&run,
		"apply_patch",
		json!({"idempotency_key": pending_key, "patch": pending_patch}),
		"test",
	)
	.await
	.unwrap() else {
		panic!("expected receipt recovery from the Runner");
	};
	let Err(waiting) = run_outside(unapplied, &run, &scope.cache_entry).await else {
		panic!("an unapplied patch waits for the storage hold");
	};
	assert!(matches!(waiting, Error::TaskPodCapacityPending(_)));

	let runtime2 = Arc::new(Runtime::default());
	runtime2.file("notes.md", b"notes");
	let (mut scope2, run2, _) = invoke_fixture("file_read", json!({}));
	scope2.pod = Some(context(runtime2));
	scope2.storage_write_hold = Some(crate::CapacityPending {
		reason: "node storage pressure".into(),
		waited_seconds: 120,
	});
	let read_ok = crate::OutsideTx::test_root(async |outside| {
		super::invoke(
			&mut scope2,
			&run2,
			"file_read",
			json!({"path": "notes.md"}),
			"test",
		)
		.await
	})
	.await
	.expect("file_read must remain allowed during storage write hold");
	assert!(matches!(read_ok, Invocation::Pod(_)));
}

#[tokio::test]
async fn delete_only_apply_patch_requires_write_authority_during_storage_hold() {
	let runtime = Arc::new(Runtime::default());
	runtime.file("notes.md", b"notes");
	let (mut scope, mut run, _) = invoke_fixture("apply_patch", json!({}));
	scope.pod = Some(context(runtime));
	scope.storage_write_hold = Some(crate::CapacityPending {
		reason: "node storage pressure".into(),
		waited_seconds: 60,
	});
	run.control = aidash_domain::RunControl::Paused;

	let err = crate::OutsideTx::test_root(async |outside| {
		super::invoke(
			&mut scope,
			&run,
			"apply_patch",
			json!({
				"idempotency_key": Uuid::new_v4(),
				"patch": "*** Begin Patch\n*** Delete File: notes.md\n*** End Patch",
			}),
			"test",
		)
		.await
	})
	.await;
	assert!(matches!(err, Err(error) if error.pod_fault() == Some(&PodFault::RunNotActive)));
}

/// A search meets the same moved Pod as a read (#1344): one call, its typed end
/// and no second attempt under it. The harness turns the error into the answer
/// that lets the Run go on.
#[tokio::test]
async fn a_search_of_a_moved_task_pod_ends_typed_after_one_call() {
	use aidash_domain::settlement::{BoundaryFailure, PlacementFailureCode};

	let runtime = Arc::new(Runtime::default());
	runtime.file("report.md", b"settled");
	*runtime.stale.lock().unwrap() = 1;
	let (mut scope, run, _) = invoke_fixture("file_search", json!({}));
	scope.pod = Some(context(runtime.clone()));
	let input = json!({"task":Uuid::new_v4(),"scope":"scratch","mode":"literal","query":"settled"});

	let error = invoke(&mut scope, &run, "file_search", input, "final-check")
		.await
		.expect_err("a moved Task Pod must end the search");
	assert!(matches!(error, Error::StaleTaskPodRead), "{error:?}");
	assert_eq!(
		crate::settlement_mappers::map_application_error(&error),
		BoundaryFailure::Placement(PlacementFailureCode::StaleGeneration)
	);
	assert_eq!(runtime.calls(), ["file_search"]);
}
