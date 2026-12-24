use super::*;
use crate::{Error, ports::semantic::mutations::SemanticEntriesSession};
use aidash_domain::semantic::{
	EmbeddingConfig, Source, VectorConfig,
	indexing::IndexingSpec,
	mutations::{Entry, History, Index},
};
use async_trait::async_trait;
use chrono::Utc;
use rstest::rstest;
use serde_json::{Value, json};
use std::collections::BTreeSet;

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
		max_sources: 8,
		max_results: 2,
		max_result_tokens: 128,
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
fn entry() -> Entry {
	Entry {
		id: Uuid::from_u128(2),
		thread_id: Uuid::from_u128(1),
		key: "key".into(),
		source: json!({"kind":"memory","text":"content"}),
		agent: None,
		metadata: json!({}),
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

struct Scope {
	calls: Vec<&'static str>,
	denied: BTreeSet<String>,
	fail: Option<&'static str>,
	old: Option<Entry>,
	written: Option<Entry>,
	dependencies: Vec<(Uuid, i64)>,
	entries: Vec<Entry>,
	text: Option<String>,
	digest: Option<String>,
	source_invalidated: bool,
}
impl Default for Scope {
	fn default() -> Self {
		Self {
			calls: vec![],
			denied: BTreeSet::new(),
			fail: None,
			old: None,
			written: None,
			dependencies: vec![],
			entries: vec![],
			text: Some("content".into()),
			digest: Some(content_digest("content")),
			source_invalidated: false,
		}
	}
}
impl Scope {
	fn touch(&mut self, call: &'static str) -> Result<()> {
		self.calls.push(call);
		if self.fail == Some(call) {
			return Err(Error::Port(Box::new(std::io::Error::other(
				"scoped adapter fault",
			))));
		}
		Ok(())
	}
}
impl crate::ports::authorization::visibility::RowOutcome for Scope {}
#[async_trait]
impl SemanticEntriesSession for Scope {
	async fn thread(&mut self, _thread: Uuid, action: &str) -> Result<()> {
		self.touch("thread")?;
		if self.denied.contains(action) {
			return Err(Error::Forbidden);
		}
		Ok(())
	}
	async fn index(&mut self, _thread: Uuid, exclusive: bool) -> Result<Index> {
		self.touch(if exclusive {
			"index_update"
		} else {
			"index_share"
		})?;
		Ok(index())
	}
	async fn by_key(&mut self, _thread: Uuid, _key: &str) -> Result<Option<Entry>> {
		self.touch("by_key")?;
		Ok(self.old.clone())
	}
	fn saved(&mut self) -> Result<Value> {
		self.touch("saved")?;
		Ok(json!({"subject":"worker"}))
	}
	async fn permits(&mut self, _entry: &Entry, action: &str) -> Result<bool> {
		self.touch(if action == "semantic.read" {
			"read"
		} else {
			"write"
		})?;
		Ok(!self.denied.contains(action))
	}
	async fn source(&mut self, _thread: Uuid, _source: &Source) -> Result<Option<String>> {
		self.touch("source")?;
		Ok(self.text.clone())
	}
	async fn count(&mut self, _thread: Uuid) -> Result<i64> {
		self.touch("count")?;
		Ok(0)
	}
	async fn put(&mut self, entry: Entry, _authority: Value) -> Result<Entry> {
		self.touch("put")?;
		self.written = Some(entry.clone());
		Ok(entry)
	}
	async fn schedule(&mut self, _entry: &Entry, _collection: &str) -> Result<()> {
		self.touch("schedule")
	}
	async fn history(
		&mut self,
		_thread: Uuid,
		_id: Uuid,
		_revision: i64,
		_state: &str,
		_detail: &str,
	) -> Result<()> {
		self.touch("history")
	}
	async fn list(&mut self, _thread: Uuid) -> Result<Vec<Entry>> {
		panic!("unexpected entry operation: list")
	}
	async fn lock_entry(&mut self, _thread: Uuid, _id: Uuid) -> Result<Option<Entry>> {
		panic!("unexpected entry operation: lock_entry")
	}
	async fn reindex_replay(&mut self, _id: Uuid, _revision: i64) -> Result<bool> {
		panic!("unexpected entry operation: reindex_replay")
	}
	async fn change(
		&mut self,
		_thread: Uuid,
		_id: Uuid,
		_point: Uuid,
		_index_revision: i64,
		_delete: bool,
		_authority: Value,
	) -> Result<Entry> {
		panic!("unexpected entry operation: change")
	}
	async fn history_page(&mut self, _thread: Uuid, _cursor: i64) -> Result<Vec<History>> {
		panic!("unexpected entry operation: history_page")
	}
	async fn history_entry(&mut self, _id: Uuid) -> Result<Entry> {
		panic!("unexpected entry operation: history_entry")
	}
}
#[async_trait]
impl SemanticMemoryReadSession for Scope {
	async fn classified_output_source(
		&mut self,
		thread: Uuid,
		source: &Source,
		_: &mut Vec<Uuid>,
	) -> Result<Option<String>> {
		SemanticEntriesSession::source(self, thread, source).await
	}
	async fn permits(&mut self, entry: &Entry, action: &str) -> Result<bool> {
		SemanticEntriesSession::permits(self, entry, action).await
	}
	async fn source(&mut self, thread: Uuid, source: &Source) -> Result<Option<String>> {
		SemanticEntriesSession::source(self, thread, source).await
	}
	async fn source_invalidated(&mut self, _: Uuid, _: &Source) -> Result<bool> {
		Ok(self.source_invalidated)
	}
	async fn image_visible(&mut self, _: Uuid, _: &Source) -> Result<bool> {
		Ok(!self.denied.contains("image"))
	}

	async fn dependencies(&mut self, _: Uuid) -> Result<Vec<(Uuid, i64)>> {
		self.touch("dependencies")?;
		Ok(self.dependencies.clone())
	}
	async fn entry(&mut self, id: Uuid) -> Result<Option<Entry>> {
		self.touch("entry")?;
		Ok(crate::OutsideTx::test_root(async |outside| {
			self.entries
				.iter()
				.find(outside, |entry| entry.id == id)
				.await
		})
		.cloned())
	}
	async fn point_digest(&mut self, _: Uuid) -> Result<Option<String>> {
		self.touch("digest")?;
		Ok(self.digest.clone())
	}
}

#[rstest]
#[case::revision("revision", Failure::Invalidated)]
#[case::missing_entry("missing", Failure::Invalidated)]
#[case::missing_source("source", Failure::Invalidated)]
#[case::changed_content("digest", Failure::Invalidated)]
#[case::lost_authority("authority", Failure::Authority)]
#[tokio::test]
async fn dependency_recheck_reports_the_actual_local_cause(
	#[case] change: &str,
	#[case] expected: Failure,
) {
	let entry = entry();
	let mut scope = Scope {
		dependencies: vec![(entry.id, entry.revision)],
		entries: vec![entry],
		..Default::default()
	};
	match change {
		"revision" => scope.entries[0].revision += 1,
		"missing" => scope.entries.clear(),
		"source" => scope.source_invalidated = true,
		"digest" => scope.text = Some("changed".into()),
		"authority" => {
			scope.denied.insert("semantic.read".into());
		}
		_ => unreachable!(),
	}
	assert_eq!(
		reads_invalidity(&mut scope, Uuid::from_u128(7), &mut vec![])
			.await
			.unwrap(),
		Some(expected)
	);
}
#[rstest]
#[case::empty(false)]
#[case::complete(true)]
#[tokio::test]
async fn unchanged_dependencies_remain_visible(#[case] dependency: bool) {
	let entry = entry();
	let mut scope = Scope::default();
	if dependency {
		scope.dependencies.push((entry.id, entry.revision));
		scope.entries.push(entry);
	}
	assert!(reads_visible(&mut scope, Uuid::from_u128(7)).await.unwrap());
	assert_eq!(
		scope.calls,
		if dependency {
			vec!["dependencies", "entry", "read", "source", "digest"]
		} else {
			vec!["dependencies"]
		}
	);
}

#[rstest]
#[case::deleted("deleted")]
#[case::revision("revision")]
#[case::revoked("revoked")]
#[case::source_removed("source")]
#[case::source_changed("digest")]
#[case::missing_digest("missing_digest")]
#[tokio::test]
async fn changed_dependencies_prevent_content_delivery(#[case] change: &str) {
	let entry = entry();
	let mut scope = Scope {
		dependencies: vec![(entry.id, entry.revision)],
		entries: vec![entry],
		..Default::default()
	};
	match change {
		"deleted" => scope.entries[0].deleted = true,
		"revision" => scope.entries[0].revision += 1,
		"revoked" => {
			scope.denied.insert("semantic.read".into());
		}
		"source" => scope.text = None,
		"digest" => scope.text = Some("changed content".into()),
		"missing_digest" => scope.digest = None,
		_ => unreachable!(),
	}
	assert!(!reads_visible(&mut scope, Uuid::from_u128(7)).await.unwrap());
	if matches!(change, "deleted" | "revision") {
		assert_eq!(scope.calls, ["dependencies", "entry"]);
	}
	if change == "revoked" {
		assert_eq!(scope.calls, ["dependencies", "entry", "read"]);
	}
}

#[rstest]
#[tokio::test]
async fn corrupt_persisted_source_is_a_storage_error() {
	let mut entry = entry();
	entry.source = json!({"kind":"invalid"});
	let mut scope = Scope {
		dependencies: vec![(entry.id, entry.revision)],
		entries: vec![entry],
		..Default::default()
	};
	assert!(matches!(
		reads_visible(&mut scope, Uuid::from_u128(7)).await,
		Err(Error::Json(_))
	));
	assert_eq!(scope.calls, ["dependencies", "entry", "read"]);
}

#[rstest]
#[tokio::test]
async fn every_dependency_is_checked_before_content_is_visible() {
	let first = entry();
	let mut second = first.clone();
	second.id = Uuid::from_u128(8);
	second.revision = 2;
	let mut scope = Scope {
		dependencies: vec![(first.id, first.revision), (second.id, 1)],
		entries: vec![first, second],
		..Default::default()
	};
	assert!(!reads_visible(&mut scope, Uuid::from_u128(7)).await.unwrap());
	assert_eq!(
		scope.calls,
		["dependencies", "entry", "read", "source", "digest", "entry"]
	);
}

#[rstest]
#[tokio::test]
async fn missing_native_dependency_denies_without_policy_or_digest() {
	let mut scope = Scope {
		dependencies: vec![(Uuid::from_u128(999), 1)],
		..Default::default()
	};
	assert!(
		!reads_visible(&mut scope, Uuid::from_u128(10))
			.await
			.unwrap()
	);
	assert_eq!(scope.calls, vec!["dependencies", "entry"]);
}

fn attachment_entry() -> Entry {
	let mut entry = entry();
	entry.source = json!({"kind":"attachment_image","message_id":Uuid::from_u128(20),"attachment_id":Uuid::from_u128(21)});
	entry
}

#[rstest]
#[case::readable(Some("Photo from this morning".to_owned()), true)]
#[case::message_hidden(None, false)]
#[tokio::test]
async fn an_attachment_image_read_stays_visible_only_with_its_message(
	#[case] message: Option<String>,
	#[case] visible: bool,
) {
	// Arrange: the point holds no text, so only the message text is checked.
	let entry = attachment_entry();
	let mut scope = Scope {
		dependencies: vec![(entry.id, entry.revision)],
		entries: vec![entry],
		text: message,
		digest: Some("an image digest".into()),
		..Default::default()
	};

	// Act
	let result = reads_visible(&mut scope, Uuid::from_u128(7)).await.unwrap();
	let invalidity = reads_invalidity(&mut scope, Uuid::from_u128(7), &mut vec![])
		.await
		.unwrap();

	// Assert
	assert_eq!(result, visible);
	assert_eq!(
		invalidity,
		(!visible).then_some(aidash_domain::semantic::Failure::Authority)
	);
	assert!(!scope.calls.contains(&"digest"), "{:?}", scope.calls);
}

#[tokio::test]
async fn an_image_read_is_refused_once_the_image_is_out_of_reach() {
	// Arrange: the message is readable, the image is not.
	let entry = attachment_entry();
	let mut scope = Scope {
		dependencies: vec![(entry.id, entry.revision)],
		entries: vec![entry],
		text: Some("Photo from this morning".into()),
		..Default::default()
	};
	scope.denied.insert("image".into());

	// Act
	let visible = reads_visible(&mut scope, Uuid::from_u128(7)).await.unwrap();
	let invalidity = reads_invalidity(&mut scope, Uuid::from_u128(7), &mut vec![])
		.await
		.unwrap();

	// Assert
	assert!(!visible);
	assert_eq!(
		invalidity,
		Some(aidash_domain::semantic::Failure::Authority)
	);
}
