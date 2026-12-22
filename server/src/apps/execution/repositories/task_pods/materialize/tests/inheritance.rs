//! The Checkpoint Tree consumers through their database seam (ADR 0239 §2c,
//! §3c, §4): a child or a retry adopts a ready tree by version id, with every
//! blob read outside a transaction and no archive read; a waiter keeps the
//! capture it pinned; a tree that will never be built fails the inheritance
//! instead of falling back to an empty base; a paused tree is waited on
//! without being asked for again; a Stowed Layer's read waits for its tree;
//! and the uninstalled patch and unrepresentable members behave as a live
//! hand-off's do.
use super::super::super::{PlacementWait, record_layer_source, tests::place_inheriting, view};
use super::*;
use crate::{
	apps::execution::{
		models::task_pods::TaskLayer,
		repositories::operations::pods::{OutsideDone, OutsideWork, capacity_wait_with_live},
	},
	authorization::access::Access,
	config::ScratchOperatorPolicy,
};
use aidash_application::ports::{
	blob_store::{BlobReader, OutsideIo, PutResult, StagedBlob, StorageGeneration},
	capabilities::{execution_pod::ExecutionPodSettings, files::ScratchSource},
};
use aidash_domain::scratch::lifecycle::CheckpointState;
use reinhardt::query::{Expr, PostgresQueryBuilder, Query};
use serde_json::json;
use std::{
	collections::HashSet,
	sync::{
		Mutex,
		atomic::{AtomicUsize, Ordering},
	},
};

/// A blob store that records every digest read, counts writes, and counts
/// calls made while the calling task held a database transaction.
struct Counting {
	inner: Arc<dyn BlobStore>,
	reads: Mutex<Vec<Digest>>,
	writes: AtomicUsize,
	under_transaction: AtomicUsize,
}

impl Counting {
	fn note(&self) {
		if crate::database::provider_io::open() != 0 {
			self.under_transaction.fetch_add(1, Ordering::SeqCst);
		}
	}
	fn read(&self, digest: Digest) {
		self.note();
		self.reads.lock().unwrap().push(digest);
	}
	fn write(&self) {
		self.note();
		self.writes.fetch_add(1, Ordering::SeqCst);
	}
	fn was_read(&self, digest: Digest) -> bool {
		self.reads.lock().unwrap().contains(&digest)
	}
	fn writes(&self) -> usize {
		self.writes.load(Ordering::SeqCst)
	}
	fn under_transaction(&self) -> usize {
		self.under_transaction.load(Ordering::SeqCst)
	}
}

#[async_trait::async_trait]
impl BlobStore for Counting {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		self.write();
		self.inner.put_if_absent(tenant, digest, size, input).await
	}
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		self.read(digest);
		self.inner.get(tenant, digest, range).await
	}
	async fn exists(&self, tenant: &str, digest: Digest) -> aidash_application::Result<bool> {
		self.note();
		self.inner.exists(tenant, digest).await
	}
	async fn delete(&self, tenant: &str, digest: Digest) -> aidash_application::Result<()> {
		self.write();
		self.inner.delete(tenant, digest).await
	}
	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		self.write();
		self.inner.delete_tenant(tenant).await
	}
	async fn put_if_absent_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		size: u64,
		generation: Option<StorageGeneration>,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		self.write();
		self.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}
	async fn get_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: Option<StorageGeneration>,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		self.read(digest);
		self.inner
			.get_at(io, tenant, digest, generation, range)
			.await
	}
	async fn exists_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: Option<StorageGeneration>,
	) -> aidash_application::Result<bool> {
		self.note();
		self.inner.exists_at(io, tenant, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: Option<StorageGeneration>,
	) -> aidash_application::Result<()> {
		self.write();
		self.inner.delete_at(io, tenant, digest, generation).await
	}
	async fn stage_stream_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		input: BlobReader,
	) -> aidash_application::Result<StagedBlob> {
		self.write();
		self.inner.stage_stream_at(io, tenant, input).await
	}
	async fn publish_staged_at(
		&self,
		io: OutsideIo<'_>,
		staged: StagedBlob,
		generation: StorageGeneration,
	) -> aidash_application::Result<PutResult> {
		self.write();
		self.inner.publish_staged_at(io, staged, generation).await
	}
	async fn abort_staged_at(
		&self,
		io: OutsideIo<'_>,
		staged: StagedBlob,
	) -> aidash_application::Result<()> {
		self.write();
		self.inner.abort_staged_at(io, staged).await
	}
}

/// The Rig's store over a [`Counting`] view of its blob store.
async fn counted(rig: &Rig) -> (Store, Arc<Counting>) {
	let blobs = Arc::new(Counting {
		inner: rig.store.capabilities.blob_store().await.unwrap(),
		reads: Mutex::default(),
		writes: AtomicUsize::new(0),
		under_transaction: AtomicUsize::new(0),
	});
	let mut store = rig.store.clone();
	store.capabilities = store.capabilities.clone().with_blob_store(blobs.clone());
	(store, blobs)
}

/// Settings with room for a parent's Pod and several children's.
fn roomy(rig: &Rig) -> ExecutionPodSettings {
	let mut settings = rig.settings.clone();
	settings.cpu = 8;
	settings.memory_bytes = 32 << 30;
	settings.capacity_bytes = 256 << 30;
	settings
}

async fn place(
	store: &Store,
	rig: &Rig,
	task: Uuid,
	settings: &ExecutionPodSettings,
) -> crate::Result<std::result::Result<TaskPlacement, PlacementWait>> {
	place_inheriting(store, &rig.scope, rig.space, task, settings).await
}

/// The checkpoint a placement that had to wait waits on.
fn waits_on(placed: std::result::Result<TaskPlacement, PlacementWait>) -> Option<Uuid> {
	match placed {
		Err(PlacementWait::Checkpoint(pinned)) => pinned,
		Err(other) => panic!("expected a checkpoint wait, got {other:?}"),
		Ok(_) => panic!("expected a checkpoint wait, but the Task was placed"),
	}
}

/// Record the checkpoint wait placement returned, as tool placement does.
async fn record_wait(rig: &Rig, task: Uuid, checkpoint: Option<Uuid>) {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	waits::record_checkpoint(&mut tx, "acme", task, checkpoint)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

async fn layer_row(rig: &Rig, task: Uuid) -> Option<TaskLayer> {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let row = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(task))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop();
	tx.commit().await.unwrap();
	row
}

/// Assert `task`'s Layer starts from `work` over `inherited`, above the
/// Space ancestor `source` started from.
async fn assert_adopted(rig: &Rig, task: Uuid, source: &TaskLayer, work: Uuid, inherited: Uuid) {
	let row = layer_row(rig, task).await.expect("the Task was placed");
	assert_eq!(row.base_version_id, work);
	assert_eq!(row.inherited_version_id, Some(inherited));
	assert_eq!(
		row.space_ancestor_id,
		Some(source.space_ancestor_id.unwrap_or(source.base_version_id)),
		"the child keeps its source's Space ancestor"
	);
}

/// The ending of a deadline: a policy that lets a Task wait no time at all.
fn no_patience() -> ScratchOperatorPolicy {
	let mut policy = ScratchOperatorPolicy::default();
	policy.task_pods.capacity_wait_minutes = Some(0);
	policy
}

/// What tool placement answers for `task`'s wait on `checkpoint` once its
/// deadline has passed.
async fn past_deadline(
	rig: &Rig,
	task: Uuid,
	checkpoint: Uuid,
	settings: &ExecutionPodSettings,
) -> crate::Error {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let answer = capacity_wait_with_live(
		&mut tx,
		"acme",
		rig.space,
		task,
		settings,
		&no_patience(),
		PlacementWait::Checkpoint(Some(checkpoint)),
		&HashSet::new(),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	answer
}

/// An archive whose upper wrote nothing under `work/`.
fn home_only() -> Vec<u8> {
	let mut out = Vec::new();
	member(&mut out, "home/.profile", b'0', b"export X=1\n", "");
	finish(out)
}

/// An archive with a block device, which no restore recreates.
fn with_device() -> Vec<u8> {
	let mut out = Vec::new();
	member(&mut out, "work/a.txt", b'0', b"alpha", "");
	member(&mut out, "work/disk", b'4', b"", "");
	finish(out)
}

/// A running parent whose newest copy of `bytes` has a ready tree.
async fn ready_parent(rig: &Rig, bytes: &[u8]) -> (Uuid, Uuid, read::ReadyTree) {
	let (parent, layer, _) = placed_layer(rig).await;
	let id = save_copy(rig, layer, bytes, true).await;
	request(rig, layer, id).await;
	drain(rig).await;
	(parent, layer, ready(rig, id).await)
}

/// Several children of one parent adopt the parent's ready tree by version
/// id: no version is made, nothing is uploaded, the archive is never read,
/// and no blob is read while a transaction is open.
#[rstest::rstest]
#[tokio::test]
async fn children_adopt_a_ready_tree_by_version_id(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let bytes = archive(b"shared");
	let (parent, layer, tree) = ready_parent(&rig, &bytes).await;
	let source = rig.rows(layer).await.layer;
	let before = versions(&rig).await.len();
	let (store, blobs) = counted(&rig).await;
	let settings = roomy(&rig);

	for _ in 0..3 {
		let child = rig.child(parent).await;
		let placed = place(&store, &rig, child, &settings).await.unwrap();
		assert!(placed.is_ok(), "the child adopts the ready tree");
		assert_adopted(
			&rig,
			child,
			&source,
			tree.effective_work.id,
			tree.inherited_layout.id,
		)
		.await;
	}

	assert_eq!(
		versions(&rig).await.len(),
		before,
		"adoption makes no version"
	);
	assert_eq!(blobs.writes(), 0, "adoption uploads nothing");
	assert!(
		!blobs.was_read(sha(&bytes)),
		"adoption never reads the archive"
	);
	assert_eq!(
		blobs.under_transaction(),
		0,
		"no blob is read under a transaction"
	);
	assert_eq!(crate::database::provider_io::open(), 0);
}

/// Participants of one Work Queue item share its input: the first one placed
/// adopts the enqueuer's ready tree and pins it on the item's logical Layer,
/// so a later one starts from the same versions although the enqueuer has
/// saved a newer copy with a ready tree of its own since.
#[rstest::rstest]
#[tokio::test]
async fn participants_of_an_item_share_the_tree_the_first_one_adopted(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let settings = roomy(&rig);
	let (feeder, layer, first) = ready_parent(&rig, &archive(b"first")).await;
	let source = rig.rows(layer).await.layer;
	let item = rig.task().await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	record_layer_source(&mut tx, "acme", item, feeder)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let (store, blobs) = counted(&rig).await;

	let reader = rig.child(item).await;
	assert!(
		place(&store, &rig, reader, &settings)
			.await
			.unwrap()
			.is_ok()
	);
	let newer = save_copy(&rig, layer, &archive(b"second"), true).await;
	request(&rig, layer, newer).await;
	drain(&rig).await;
	let second = ready(&rig, newer).await;
	assert_ne!(second.effective_work.id, first.effective_work.id);
	let reviewer = rig.child(item).await;
	assert!(
		place(&store, &rig, reviewer, &settings)
			.await
			.unwrap()
			.is_ok()
	);

	for task in [item, reader, reviewer] {
		assert_adopted(
			&rig,
			task,
			&source,
			first.effective_work.id,
			first.inherited_layout.id,
		)
		.await;
	}
	let shared = layer_row(&rig, item).await.unwrap();
	assert!(!shared.has_volume, "the item's own Layer is logical");
	assert_eq!(blobs.writes(), 0, "sharing uploads nothing");
	assert_eq!(blobs.under_transaction(), 0);
}

/// A child of a parent with no saved copy asks for one and pins the capture
/// it coalesces into; a second child coalesces into the same capture. Newer
/// copies saved while that capture's tree is built do not move the pin, and
/// the wait's deadline does not bounce the child while the tree progresses.
#[rstest::rstest]
#[tokio::test]
async fn a_child_keeps_the_capture_it_pinned_through_newer_copies(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (parent, layer, _) = placed_layer(&rig).await;
	let source = rig.rows(layer).await.layer;
	let settings = roomy(&rig);
	let child = rig.child(parent).await;

	let pinned = waits_on(place(&rig.store, &rig, child, &settings).await.unwrap())
		.expect("the child pins the capture it asked for");
	record_wait(&rig, child, Some(pinned)).await;
	let row = checkpoint(&rig, layer, pinned).await;
	assert_eq!(row.state, CheckpointState::Pending.as_str());
	assert!(
		row.materialization_requested_at.is_some(),
		"the capture's tree is asked for while it is captured"
	);
	let sibling = rig.child(parent).await;
	assert_eq!(
		waits_on(place(&rig.store, &rig, sibling, &settings).await.unwrap()),
		Some(pinned),
		"a second child coalesces into the same capture"
	);

	upload_copy(&rig, layer, pinned, &archive(b"pinned"), true).await;
	assert!(
		matches!(tree(&rig, pinned).await, read::TreeStatus::Pending),
		"the tree asked for while capturing starts once the copy is saved"
	);
	let newer = [
		save_copy(&rig, layer, &archive(b"second"), true).await,
		save_copy(&rig, layer, &archive(b"third"), true).await,
	];

	assert_eq!(
		waits_on(place(&rig.store, &rig, child, &settings).await.unwrap()),
		Some(pinned),
		"the pinned child keeps its capture"
	);
	for id in newer {
		assert!(
			matches!(tree(&rig, id).await, read::TreeStatus::NotRequested),
			"a newer copy is not asked for on the pinned child's behalf"
		);
	}
	let answer = past_deadline(&rig, child, pinned, &settings).await;
	assert!(
		matches!(answer, crate::Error::TaskPodCapacityPending(_)),
		"a wait whose tree progresses is not bounced: {answer:?}"
	);

	drain(&rig).await;
	let tree = ready(&rig, pinned).await;
	assert!(
		place(&rig.store, &rig, child, &settings)
			.await
			.unwrap()
			.is_ok()
	);
	assert_adopted(
		&rig,
		child,
		&source,
		tree.effective_work.id,
		tree.inherited_layout.id,
	)
	.await;
}

/// The Layer of a failed Node Task, still placed and running, and the Task's
/// retry under the same parent.
async fn retried(rig: &Rig) -> (Uuid, Uuid) {
	let root = rig.task().await;
	let failed = rig.child(root).await;
	let (layer, placed) = rig.place(failed).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	let retry = rig.child(root).await;
	let handoff = json!({
		"path": ["node-a"],
		"asking_run": Uuid::new_v4().to_string(),
		"goal": "ship",
	});
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	for (task, failed) in [(failed, true), (retry, false)] {
		let mut update = Query::update();
		update
			.table("tasks")
			.value("node_handoff", handoff.clone())
			.and_where(Expr::col("id").eq(Expr::value(task)));
		if failed {
			update
				.value("status", "FAILED")
				.value("owner", Option::<String>::None);
		}
		crate::database::native::query(&update.to_string(PostgresQueryBuilder))
			.execute(&mut *tx)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();
	(layer, retry)
}

/// A retry continues from the failed attempt's tree: while that Layer has
/// no saved copy the retry pins the capture it asked for, and once the tree
/// is ready it adopts it.
#[rstest::rstest]
#[tokio::test]
async fn a_retry_inherits_the_failed_attempts_tree_through_its_pinned_capture(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (layer, retry) = retried(&rig).await;
	let source = rig.rows(layer).await.layer;
	let settings = roomy(&rig);

	let pinned = waits_on(place(&rig.store, &rig, retry, &settings).await.unwrap())
		.expect("the retry pins the capture it asked for");
	record_wait(&rig, retry, Some(pinned)).await;
	assert_eq!(
		waits_on(place(&rig.store, &rig, retry, &settings).await.unwrap()),
		Some(pinned),
		"the retry waits on its capture while it is captured"
	);
	assert!(layer_row(&rig, retry).await.is_none());

	upload_copy(&rig, layer, pinned, &archive(b"attempt"), true).await;
	drain(&rig).await;
	let tree = ready(&rig, pinned).await;
	let (store, blobs) = counted(&rig).await;
	assert!(place(&store, &rig, retry, &settings).await.unwrap().is_ok());
	assert_adopted(
		&rig,
		retry,
		&source,
		tree.effective_work.id,
		tree.inherited_layout.id,
	)
	.await;
	assert_eq!(blobs.writes(), 0);
	assert_eq!(blobs.under_transaction(), 0);
}

/// A tree that will never be built fails the inheritance of a retry and of a
/// child alike: no Layer starts from an empty base, and the checkpoint stays
/// saved.
#[rstest::rstest]
#[tokio::test]
async fn an_unbuildable_tree_fails_inheritance_without_an_empty_base(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let settings = roomy(&rig);
	let (attempt, retry) = retried(&rig).await;
	let (parent, parent_layer, _) = placed_layer(&rig).await;
	let child = rig.child(parent).await;

	for (task, layer) in [(retry, attempt), (child, parent_layer)] {
		// A copy without capture inputs cannot be derived.
		let id = save_copy(&rig, layer, &archive(b"legacy"), false).await;
		request(&rig, layer, id).await;
		drain(&rig).await;
		assert!(matches!(tree(&rig, id).await, read::TreeStatus::Failed(_)));

		match place(&rig.store, &rig, task, &settings).await {
			Err(crate::Error::Conflict(message)) => {
				assert!(message.contains("CHECKPOINT_TREE_FAILED"), "{message}");
				assert!(message.contains(&id.to_string()), "{message}");
			}
			Err(other) => panic!("expected an explicit failure, got {other:?}"),
			Ok(_) => panic!("expected an explicit failure, but the Task was placed or waits"),
		}
		assert!(
			layer_row(&rig, task).await.is_none(),
			"no Layer starts empty"
		);
		assert_eq!(
			checkpoint(&rig, layer, id).await.state,
			CheckpointState::Saved.as_str(),
			"the checkpoint stays saved"
		);
	}
}

/// A tree paused on a full Tenant is waited on without being asked for
/// again, so placement does not restart it; the wait is not progress, so its
/// deadline applies. Once maintenance asks again and the tree is built, a
/// child adopts it.
#[rstest::rstest]
#[tokio::test]
async fn a_paused_tree_is_waited_on_without_asking_again(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let settings = roomy(&rig);
	let (parent, layer, _) = placed_layer(&rig).await;
	let source = rig.rows(layer).await.layer;
	let id = save_copy(&rig, layer, &archive(b"quota"), true).await;
	request(&rig, layer, id).await;
	set_retained_limit(&rig, Some(1)).await;
	drain(&rig).await;
	assert!(matches!(
		tree(&rig, id).await,
		read::TreeStatus::QuotaBlocked
	));
	let child = rig.child(parent).await;

	for _ in 0..2 {
		assert_eq!(
			waits_on(place(&rig.store, &rig, child, &settings).await.unwrap()),
			Some(id)
		);
	}
	record_wait(&rig, child, Some(id)).await;
	assert!(
		materialize_commands(&rig).await.is_empty(),
		"placement asks for nothing"
	);
	assert!(matches!(
		tree(&rig, id).await,
		read::TreeStatus::QuotaBlocked
	));
	match past_deadline(&rig, child, id, &settings).await {
		crate::Error::Conflict(message) => {
			assert!(message.contains("TASK_CAPACITY_EXHAUSTED"), "{message}");
		}
		other => panic!("a paused tree is not progress: {other:?}"),
	}

	set_retained_limit(&rig, None).await;
	maintain(&rig.store, FAST).await.unwrap();
	drain(&rig).await;
	let tree = ready(&rig, id).await;
	assert!(
		place(&rig.store, &rig, child, &settings)
			.await
			.unwrap()
			.is_ok()
	);
	assert_adopted(
		&rig,
		child,
		&source,
		tree.effective_work.id,
		tree.inherited_layout.id,
	)
	.await;
}

/// Stow a running Layer as the outbox and the Runner would, its copy an
/// archive of `bytes`; `provenance` false leaves the copy without capture
/// inputs. Returns the Stow copy's checkpoint.
async fn stow(
	rig: &Rig,
	layer: Uuid,
	placed: &TaskPlacement,
	bytes: &[u8],
	provenance: bool,
) -> Uuid {
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, Event::Wait, now).await;
	let gone = rig
		.step(
			layer,
			observed(
				placed,
				ObservationKind::PodGone {
					uid: "uid-1".into(),
					reason: PodEndReason::Stopped,
				},
				now,
			),
			now,
		)
		.await;
	let key = gone
		.step
		.commands
		.iter()
		.find_map(|c| match c {
			Command::TakeSnapshot { checkpoint, .. } => Some(*checkpoint),
			_ => None,
		})
		.expect("the Stow copy is taken once no sandbox writes");
	let generation = gone.step.slot.layer.task_generation;
	let digest = store_archive(rig, bytes).await;
	let saved = rig
		.step(
			layer,
			layer_report(
				layer,
				generation,
				ObservationKind::SnapshotUploaded {
					checkpoint: key,
					digest: digest.to_string(),
					bytes: bytes.len() as u64,
				},
			),
			now,
		)
		.await;
	assert_eq!(saved.step.ignored, None, "the Stow copy is saved");
	if provenance {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let mut rows = lifecycle::load(&mut tx, layer).await.unwrap().unwrap();
		let capture = lifecycle::Capture::of(&rows.layer, generation);
		lifecycle::record_capture(&mut *tx, &mut rows, key, &capture, bytes.len() as u64)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	if saved.step.slot.layer.state != LayerState::Stowed {
		let deleted = rig
			.step(
				layer,
				layer_report(
					layer,
					generation,
					ObservationKind::VolumeGone {
						claim_uid: Some("claim-1".into()),
					},
				),
				now,
			)
			.await;
		assert_eq!(deleted.step.slot.layer.state, LayerState::Stowed);
	}
	let digest = digest.to_string();
	rig.rows(layer)
		.await
		.checkpoints
		.into_iter()
		.find(|row| row.digest.as_deref() == Some(digest.as_str()))
		.expect("the Stow copy is a checkpoint")
		.id
}

/// One pass of a Scratch Space read of `layer`'s saved tree under a short
/// Access transaction, as a tool's authority makes it.
async fn read_pass(
	store: &Store,
	layer: &TaskLayer,
	drawn: Option<&OutsideDone>,
) -> crate::Result<ScratchSource> {
	let mut access = Access::begin_subject(store, "acme", "alice", false)
		.await
		.unwrap();
	let result = view::saved_layer(store, &mut access, layer, drawn)
		.await
		.map_err(crate::Error::from);
	access.finish(result).await
}

/// The work a first pass handed to the transaction's owner.
fn handed_back(result: crate::Result<ScratchSource>) -> Box<OutsideWork> {
	match result {
		Err(crate::Error::OutsideTransaction(work)) => work.into_work(),
		Err(other) => panic!("expected work for the transaction's owner, got {other:?}"),
		Ok(_) => panic!("expected work for the transaction's owner, got an answer"),
	}
}

/// A read of a Stowed Layer asks for its tree with no transaction open and
/// says the read is pending, which a call retries; once the tree is built
/// the read answers from it, with no blob read under a transaction.
#[rstest::rstest]
#[tokio::test]
async fn a_stowed_read_waits_for_its_tree_then_reads_it(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, placed) = placed_layer(&rig).await;
	let id = stow(&rig, layer, &placed, &archive(b"stowed"), true).await;
	let row = layer_row(&rig, task).await.unwrap();
	let (store, blobs) = counted(&rig).await;
	assert!(matches!(
		tree(&rig, id).await,
		read::TreeStatus::NotRequested
	));

	for _ in 0..2 {
		let work = handed_back(read_pass(&store, &row, None).await);
		let drawn = work.run(&store).await.unwrap();
		match read_pass(&store, &row, Some(&drawn)).await {
			Err(crate::Error::TaskPodCapacityPending(pending)) => {
				assert!(
					pending.reason.contains("CHECKPOINT_TREE_PENDING"),
					"{}",
					pending.reason
				);
				assert!(
					pending.reason.contains(&id.to_string()),
					"{}",
					pending.reason
				);
			}
			Err(other) => panic!("expected a pending read, got {other:?}"),
			Ok(_) => panic!("expected a pending read, got an answer"),
		}
		assert!(matches!(tree(&rig, id).await, read::TreeStatus::Pending));
	}
	assert_eq!(
		materialize_commands(&rig).await.len(),
		1,
		"the requests coalesce"
	);

	drain(&rig).await;
	ready(&rig, id).await;
	let work = handed_back(read_pass(&store, &row, None).await);
	let drawn = work.run(&store).await.unwrap();
	match read_pass(&store, &row, Some(&drawn)).await.unwrap() {
		ScratchSource::Elsewhere { read, .. } => {
			assert_eq!(read["source"], "task_layer");
			assert_eq!(read["task"], json!(task));
		}
		_ => panic!("a Stowed Layer is read elsewhere"),
	}
	assert_eq!(
		blobs.under_transaction(),
		0,
		"no blob is read under a transaction"
	);
	assert_eq!(blobs.writes(), 0);
}

/// A Stowed Layer whose tree will never be built fails its read at once,
/// distinct from a pending read, and hands nothing to the transaction's
/// owner.
#[rstest::rstest]
#[tokio::test]
async fn a_stowed_read_of_an_unbuildable_tree_fails(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, placed) = placed_layer(&rig).await;
	let id = stow(&rig, layer, &placed, &archive(b"legacy"), false).await;
	let row = layer_row(&rig, task).await.unwrap();
	let work = handed_back(read_pass(&rig.store, &row, None).await);
	work.run(&rig.store).await.unwrap();
	drain(&rig).await;
	assert!(matches!(tree(&rig, id).await, read::TreeStatus::Failed(_)));

	match read_pass(&rig.store, &row, None).await {
		Err(crate::Error::Conflict(message)) => {
			assert!(message.contains("CHECKPOINT_TREE_FAILED"), "{message}");
		}
		Err(other) => panic!("expected a terminal failure, got {other:?}"),
		Ok(_) => panic!("expected a terminal failure, got an answer"),
	}
	assert_eq!(
		checkpoint(&rig, layer, id).await.state,
		CheckpointState::Saved.as_str()
	);
}

/// Give `layer` an uninstalled patch that writes `patched.txt`, returning
/// the file's digest.
async fn give_patch(rig: &Rig, layer: Uuid) -> Digest {
	let file = store_archive(rig, b"patched").await;
	let paths = serde_json::to_vec(&json!({"patched.txt": file.to_string()})).unwrap();
	let patch = loose_version(rig, &[("paths.json", paths.as_slice())]).await;
	sqlx::query("UPDATE execution_task_layers SET boot_patch = $1 WHERE id = $2")
		.bind(json!({
			"id": patch.id,
			"digest": patch.digest,
			"manifest_bytes": patch.manifest_bytes,
		}))
		.bind(layer)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	file
}

/// The source's uninstalled patch lies over a tree whose upper wrote
/// nothing under `work/`, as a live hand-off installs it: the child gets two
/// new versions, staged outside every transaction and promoted with the
/// placement. A tree whose upper wrote `work/` is adopted as it is.
#[rstest::rstest]
#[tokio::test]
async fn the_uninstalled_patch_lies_over_a_tree_only_where_a_hand_off_would(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let settings = roomy(&rig);
	let (untouched, untouched_layer, untouched_tree) = ready_parent(&rig, &home_only()).await;
	let (wrote, wrote_layer, wrote_tree) = ready_parent(&rig, &archive(b"wrote")).await;
	let file = give_patch(&rig, untouched_layer).await;
	give_patch(&rig, wrote_layer).await;
	let (store, blobs) = counted(&rig).await;

	let child = rig.child(untouched).await;
	assert!(place(&store, &rig, child, &settings).await.unwrap().is_ok());
	let row = layer_row(&rig, child).await.unwrap();
	assert_ne!(row.base_version_id, untouched_tree.effective_work.id);
	let base = versions(&rig)
		.await
		.into_iter()
		.find(|version| version.id == row.base_version_id)
		.expect("the patched work is a version of the Space");
	let files = fold::load_base(&rig.store, "acme", &base.digest, base.manifest_bytes as u64)
		.await
		.unwrap();
	assert_eq!(files.get("patched.txt"), Some(&file));
	assert!(
		row.inherited_version_id
			.is_some_and(|id| id != untouched_tree.inherited_layout.id),
		"the patched layout is a version of its own"
	);
	assert!(blobs.writes() > 0, "the patched manifests are staged");
	assert_eq!(
		blobs.under_transaction(),
		0,
		"staging runs outside every transaction"
	);
	let staged: i64 = sqlx::query_scalar("SELECT count(*) FROM core_blob_uploads")
		.fetch_one(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(staged, 0, "placement promoted every reservation");
	collect(&rig).await;
	assert!(
		version_exists(&rig, row.base_version_id).await,
		"the child names its version"
	);

	let child = rig.child(wrote).await;
	let source = rig.rows(wrote_layer).await.layer;
	assert!(place(&store, &rig, child, &settings).await.unwrap().is_ok());
	assert_adopted(
		&rig,
		child,
		&source,
		wrote_tree.effective_work.id,
		wrote_tree.inherited_layout.id,
	)
	.await;
}

/// A tree with a member no restore recreates refuses the child, as a live
/// hand-off does, after reading only its layout with no transaction open.
#[rstest::rstest]
#[tokio::test]
async fn an_unrepresentable_member_refuses_the_child_outside_a_transaction(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let settings = roomy(&rig);
	let bytes = with_device();
	let (parent, _, _) = ready_parent(&rig, &bytes).await;
	let (store, blobs) = counted(&rig).await;
	let child = rig.child(parent).await;

	match place(&store, &rig, child, &settings).await {
		Err(crate::Error::Conflict(message)) => {
			assert!(message.contains("cannot represent work/disk"), "{message}");
		}
		Err(other) => panic!("expected the hand-off refusal, got {other:?}"),
		Ok(_) => panic!("expected the hand-off refusal, but the Task was placed or waits"),
	}
	assert!(layer_row(&rig, child).await.is_none());
	assert!(!blobs.was_read(sha(&bytes)), "the archive is never read");
	assert_eq!(
		blobs.under_transaction(),
		0,
		"the layout is read outside a transaction"
	);
	assert_eq!(blobs.writes(), 0);
}
