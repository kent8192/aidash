use super::*;
use crate::outside_tx::Within;
use futures_util::future::BoxFuture;
use std::sync::{Arc, Mutex};

async fn configure(
	repository: &Repository,
	thread: Uuid,
	revision: i64,
	spec: IndexingSpec,
	acknowledged: bool,
) -> Result<Index> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			super::configure(repository, outside, thread, revision, spec, acknowledged).await
		},
	))
	.await
}

async fn configure_for_tenant(
	repository: &Repository,
	thread: Uuid,
	revision: i64,
	options: IndexingSpec<()>,
	acknowledged: bool,
) -> Result<Index> {
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			super::configure_for_tenant(
				repository,
				outside,
				thread,
				revision,
				options,
				acknowledged,
			)
			.await
		},
	))
	.await
}

#[derive(Clone, Default)]
struct Configuration {
	calls: Arc<Mutex<Vec<&'static str>>>,
	fail: Option<&'static str>,
	old: Option<Index>,
	counts: (i64, usize),
	committed: bool,
}
impl Configuration {
	fn with_old(mut self, old: Index) -> Self {
		self.old = Some(old);
		self
	}
	fn with_failure(mut self, failure: &'static str) -> Self {
		self.fail = Some(failure);
		self
	}
	fn with_counts(mut self, counts: (i64, usize)) -> Self {
		self.counts = counts;
		self
	}
	fn touch(&self, name: &'static str) -> Result<()> {
		self.calls.lock().unwrap().push(name);
		if self.fail == Some(name) {
			return Err(Error::Internal(name.into()));
		}
		Ok(())
	}
}
struct Repository(Configuration);
impl SemanticConfigurationRepository for Repository {
	fn validate(&self, _: &IndexingSpec) -> Result<()> {
		self.0.touch("validate")
	}
	fn with_session<'o>(
		&'o self,
		_outside: &'o mut OutsideTx,
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn SemanticConfigurationSession,
					Within<'s, 'o>,
				) -> BoxFuture<'s, Result<()>>
				+ Send
				+ 'o,
		>,
	) -> BoxFuture<'o, Result<()>> {
		Box::pin(async move {
			self.0.touch("begin")?;
			let mut session = self.0.clone();
			let result = work(&mut session, std::marker::PhantomData).await;
			if result.is_ok() {
				session.touch("commit")?;
				session.committed = true;
			}
			result
		})
	}
}
impl Drop for Configuration {
	fn drop(&mut self) {
		if !self.committed {
			self.calls.lock().unwrap().push("rollback");
		}
	}
}
#[async_trait]
impl SemanticConfigurationSession for Configuration {
	async fn lock_thread(&mut self, _: Uuid) -> Result<()> {
		self.touch("thread")
	}
	async fn authorize(&mut self, _: Uuid) -> Result<()> {
		self.touch("authorize")
	}
	async fn tenant(&mut self, _: Uuid) -> Result<String> {
		self.touch("tenant")?;
		Ok("tenant".into())
	}
	async fn lock_active_embedding(
		&mut self,
		_: &str,
	) -> Result<aidash_domain::semantic::EmbeddingConfig> {
		self.touch("embedding")?;
		let mut embedding = spec().embedding;
		embedding.model = "tenant-embedding".into();
		Ok(embedding)
	}
	async fn index(&mut self, _: Uuid) -> Result<Option<Index>> {
		self.touch("index")?;
		Ok(self.old.clone())
	}
	async fn counts(&mut self, _: Uuid) -> Result<(i64, usize)> {
		self.touch("counts")?;
		Ok(self.counts)
	}
	async fn replace(
		&mut self,
		thread: Uuid,
		tenant: &str,
		revision: i64,
		spec: Value,
		collection: &str,
	) -> Result<Index> {
		self.touch("replace")?;
		assert_eq!(tenant, "tenant");
		assert!(collection.starts_with("aidash_"));
		let mut index = index();
		index.thread_id = thread;
		index.revision = revision;
		index.spec = spec;
		index.collection = collection.into();
		Ok(index)
	}
	async fn retire_collections(&mut self, _: Uuid) -> Result<()> {
		self.touch("retire")
	}
	async fn record_collection(&mut self, _: Uuid, collection: &str, vector: Value) -> Result<()> {
		self.touch("record")?;
		assert!(collection.starts_with("aidash_"));
		assert_eq!(vector, serde_json::to_value(spec().vector).unwrap());
		Ok(())
	}
	async fn active(&mut self, _: Uuid) -> Result<Vec<Uuid>> {
		self.touch("active")?;
		Ok(vec![Uuid::from_u128(2)])
	}
	async fn reconfigure(&mut self, id: Uuid, revision: i64) -> Result<Entry> {
		self.touch("reconfigure")?;
		let mut entry = entry();
		entry.id = id;
		entry.index_revision = revision;
		Ok(entry)
	}
	async fn schedule(&mut self, entry: &Entry, _: &str) -> Result<()> {
		self.touch("schedule")?;
		assert_eq!(entry.index_revision, 1);
		Ok(())
	}
	async fn rebuild_images(&mut self, _: Uuid, max_images: usize) -> Result<()> {
		assert_eq!(max_images, spec().max_images);
		self.touch("image_rebuild")
	}
	async fn history(&mut self, _: Uuid, revision: i64) -> Result<()> {
		self.touch("history")?;
		assert_eq!(revision, 1);
		Ok(())
	}
	async fn commit(mut self: Box<Self>) -> Result<()> {
		self.touch("commit")?;
		self.committed = true;
		Ok(())
	}
}

#[rstest]
#[case::initial(false, "tenant-embedding")]
#[case::installed(true, "fixture")]
#[tokio::test]
async fn tenant_model_configures_new_indexes_and_preserves_installed_generations(
	#[case] installed: bool,
	#[case] expected: &str,
) {
	let mut configuration = Configuration::default();
	if installed {
		let mut old = index();
		old.revision = 0;
		let mut spec = spec();
		spec.embedding.model = "fixture".into();
		old.spec = serde_json::to_value(spec).unwrap();
		configuration = configuration.with_old(old);
	}
	let repository = Repository(configuration);
	let index = configure_for_tenant(
		&repository,
		Uuid::from_u128(1),
		0,
		spec().with_embedding(()),
		false,
	)
	.await
	.unwrap();
	assert_eq!(index.spec["embedding"]["model"], expected);
}

#[rstest]
#[tokio::test]
async fn configuring_commits_one_complete_immutable_generation() {
	let repository = Repository(Configuration::default());
	let result = configure(&repository, Uuid::from_u128(1), 0, spec(), false)
		.await
		.unwrap();
	assert_eq!(result.revision, 1);
	assert_eq!(result.spec, serde_json::to_value(spec()).unwrap());
	assert_eq!(
		*repository.0.calls.lock().unwrap(),
		[
			"begin",
			"authorize",
			"validate",
			"thread",
			"tenant",
			"index",
			"counts",
			"replace",
			"retire",
			"record",
			"active",
			"reconfigure",
			"schedule",
			"image_rebuild",
			"history",
			"commit"
		]
	);
}
#[rstest]
#[tokio::test]
async fn identical_config_replays_before_size_checks_or_point_retirement() {
	let repository = Repository(
		Configuration::default()
			.with_old(Index {
				revision: 1,
				..index()
			})
			.with_counts((i64::MAX, usize::MAX)),
	);
	let result = configure(&repository, Uuid::from_u128(1), 0, spec(), false)
		.await
		.unwrap();
	assert_eq!(result.revision, 1);
	assert_eq!(result.collection, "collection");
	assert_eq!(
		*repository.0.calls.lock().unwrap(),
		[
			"begin",
			"authorize",
			"validate",
			"thread",
			"tenant",
			"index",
			"commit"
		]
	);
}
#[rstest]
#[case::begin("begin")]
#[case::authorize("authorize")]
#[case::validate("validate")]
#[case::thread("thread")]
#[case::tenant("tenant")]
#[case::index("index")]
#[case::counts("counts")]
#[case::replace("replace")]
#[case::retire("retire")]
#[case::record("record")]
#[case::active("active")]
#[case::reconfigure("reconfigure")]
#[case::schedule("schedule")]
#[case::image_rebuild("image_rebuild")]
#[case::history("history")]
#[case::commit("commit")]
#[tokio::test]
async fn failed_configuration_does_not_commit_partial_generations(#[case] failure: &'static str) {
	let repository = Repository(Configuration::default().with_failure(failure));
	assert_eq!(
		configure(&repository, Uuid::from_u128(1), 0, spec(), false)
			.await
			.unwrap_err()
			.to_string(),
		failure
	);
	let calls = repository.0.calls.lock().unwrap();
	if failure == "begin" {
		assert_eq!(calls.last(), Some(&failure));
	} else {
		assert_eq!(calls.last(), Some(&"rollback"));
	}
	if failure != "commit" {
		assert!(!calls.contains(&"commit"));
	}
}
#[rstest]
#[case::negative(-1)]
#[case::overflow(i64::MAX)]
#[tokio::test]
async fn invalid_revision_never_opens_a_database_transaction(#[case] revision: i64) {
	let repository = Repository(Configuration::default());
	assert_eq!(
		configure(&repository, Uuid::from_u128(1), revision, spec(), false)
			.await
			.unwrap_err()
			.to_string(),
		"invalid index revision"
	);
	assert!(repository.0.calls.lock().unwrap().is_empty());
}
#[rstest]
#[case::sources((9,0),"index limit is below the current source count")]
#[case::bytes((0,129),"semantic index max_input_bytes is below existing memory text")]
#[tokio::test]
async fn shared_index_lock_fences_configuration_against_existing_sources(
	#[case] counts: (i64, usize),
	#[case] reason: &str,
) {
	let repository = Repository(Configuration::default().with_counts(counts));
	assert_eq!(
		configure(&repository, Uuid::from_u128(1), 0, spec(), false)
			.await
			.unwrap_err()
			.to_string(),
		reason
	);
	assert_eq!(
		*repository.0.calls.lock().unwrap(),
		[
			"begin",
			"authorize",
			"validate",
			"thread",
			"tenant",
			"index",
			"counts",
			"rollback"
		]
	);
}
#[rstest]
#[tokio::test]
async fn stale_configuration_does_not_replace_another_generation() {
	let repository = Repository(Configuration::default().with_old(index()));
	assert_eq!(
		configure(&repository, Uuid::from_u128(1), 0, spec(), false)
			.await
			.unwrap_err()
			.to_string(),
		"semantic index revision changed"
	);
	assert_eq!(
		*repository.0.calls.lock().unwrap(),
		[
			"begin",
			"authorize",
			"validate",
			"thread",
			"tenant",
			"index",
			"rollback"
		]
	);
}
