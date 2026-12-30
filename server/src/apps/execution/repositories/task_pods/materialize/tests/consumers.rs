//! What a Fold, a Stint Rebase, a saved-copy inspection, a Stowed read, an
//! inheritance and restore sizing each make of one saved checkpoint (ADR 0255
//! §3c, §4). An upper with a whiteout, an opaque directory, a hardlink, a
//! symlink and a FIFO, and an uninstalled patch, mean the same to all of
//! them; none reads the archive or reaches the blob store under a
//! transaction; and none blocks its Space while the blob store is slow. A
//! tree that is still being built is waited for, and one that never will be
//! is reported without losing what was saved.
use super::super::super::{
	PlacementWait, SpaceAncestor, cluster, events,
	fold::Files,
	inspection, new_layer,
	publication::Draft,
	stint,
	tests::counting::{Counting, Op, unlocked_while_held},
	view,
};
use super::inheritance::{
	counted, give_patch, home_only, layer_row, listing, place, query, read_saved, ready_parent,
	retried, roomy, stow,
};
use super::*;
use crate::apps::{execution::models::task_pods::TaskLayer, workspaces::models::Message};
use crate::database::{native::Transaction, test_root};
use aidash_application::{scratch::space_base::SpaceBaseRepository as _, tenancy::TenancyScope};
use aidash_domain::agent_result::{Notify, PodNotice};
use aidash_domain::{
	Task,
	deliverable::Completion,
	scratch::{
		fold::FoldResult,
		lifecycle::{CheckpointState, SAVE_ATTEMPTS, layer::save_backoff},
		space_base::SpaceBaseManifest,
	},
};
use serde_json::json;

/// The directory of the Rig's Thread, which a Fold publishes.
pub(super) fn home(rig: &Rig) -> String {
	format!("threads/{}", rig.thread)
}

pub(super) fn files<const N: usize>(entries: [(String, &[u8]); N]) -> Files {
	entries
		.into_iter()
		.map(|(path, bytes)| (path, sha(bytes)))
		.collect()
}

/// What the Space holds before the Task writes: a file it keeps, one it
/// deletes and one under a directory it replaces.
pub(super) fn seeded(rig: &Rig) -> Files {
	let dir = home(rig);
	files([
		(format!("{dir}/kept.txt"), b"kept"),
		(format!("{dir}/gone"), b"gone"),
		(format!("{dir}/fresh/old.txt"), b"old"),
	])
}

/// Make `files`, whose contents are `contents`, the Rig's current Space Base.
pub(super) async fn advance(rig: &Rig, files: Files, contents: &[&[u8]]) -> SpaceBaseVersion {
	fixtures::store_blobs(&rig.store, "acme", contents.iter().map(|c| c.to_vec())).await;
	fixtures::store_version(&rig.store, "acme", rig.space, files, true).await
}

pub(super) async fn seed(rig: &Rig) -> SpaceBaseVersion {
	advance(rig, seeded(rig), &[b"kept", b"gone", b"old"]).await
}

/// An upper with every kind of member: over [`seeded`], a new file with a
/// change time, a hardlink to it, a directory, an opaque directory with a new
/// file, a whiteout, a symlink and a FIFO, a file outside the Fold Scope, and
/// a changed and a deleted system file.
pub(super) fn every_kind(rig: &Rig) -> Vec<u8> {
	let dir = format!("work/{}", home(rig));
	let mut out = Vec::new();
	pax(&mut out, &[("AIDASH.ctime_ns", &CTIME_NS.to_string())]);
	member(&mut out, &format!("{dir}/a.txt"), b'0', b"alpha", "");
	let first = format!("{dir}/a.txt");
	member(&mut out, &format!("{dir}/link"), b'1', b"", &first);
	member(&mut out, &format!("{dir}/dir/"), b'5', b"", "");
	pax(&mut out, &[("AIDASH.xattr.trusted.overlay.opaque", "eQ==")]);
	member(&mut out, &format!("{dir}/fresh/"), b'5', b"", "");
	member(&mut out, &format!("{dir}/fresh/new.txt"), b'0', b"new", "");
	member(&mut out, &format!("{dir}/gone"), b'3', b"", "");
	member(&mut out, &format!("{dir}/sym"), b'2', b"", "a.txt");
	member(&mut out, &format!("{dir}/pipe"), b'6', b"", "");
	member(&mut out, "work/outside.txt", b'0', b"outside", "");
	member(&mut out, "etc/app.conf", b'0', b"conf", "");
	member(&mut out, "etc/removed", b'3', b"", "");
	finish(out)
}

/// The bytes [`every_kind`] restores, its hardlinked file counted once.
const EVERY_KIND_BYTES: i64 = 5 + 3 + 7 + 4;

/// The eligible files [`every_kind`] leaves over [`seeded`].
pub(super) fn eligible(rig: &Rig) -> Files {
	let dir = home(rig);
	files([
		(format!("{dir}/kept.txt"), b"kept"),
		(format!("{dir}/a.txt"), b"alpha"),
		(format!("{dir}/link"), b"alpha"),
		(format!("{dir}/fresh/new.txt"), b"new"),
	])
}

/// Every file [`every_kind`] leaves over [`seeded`].
pub(super) fn visible(rig: &Rig) -> Files {
	let mut files = eligible(rig);
	files.insert("outside.txt".into(), sha(b"outside"));
	files
}

pub(super) async fn current_files(rig: &Rig) -> Files {
	let current =
		test_root(async |outside| bases::ensure(outside, &rig.store, "acme", rig.space).await)
			.await
			.unwrap();
	files_of(rig, current.id).await
}

/// Blob reservations nobody promoted or abandoned. Abandoning one expires it
/// and leaves the row to the reaper.
async fn reservations(rig: &Rig) -> i64 {
	sqlx::query_scalar("SELECT count(*) FROM core_blob_uploads WHERE lease_until > now()")
		.fetch_one(rig.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// Neither read `archive` nor reached the blob store under a transaction, and
/// left no reservation behind.
pub(super) async fn assert_clean(rig: &Rig, blobs: &Counting, archive: &[u8]) {
	assert_eq!(
		blobs.under_transaction(),
		0,
		"no blob call runs under a transaction"
	);
	assert!(!blobs.was_read(sha(archive)), "the archive is never read");
	assert_eq!(reservations(rig).await, 0, "no reservation is left");
}

/// What another Agent receives: the words as they are when Aidash reports nothing.
fn received(completion: &Completion) -> String {
	if completion.report.is_empty() {
		completion.text.clone()
	} else {
		completion.delivery().render()
	}
}

/// Complete `task` as its Run does; returns its Completion Message.
async fn finish_task(store: Store, scope: TenancyScope, task: Uuid) -> (Uuid, String) {
	let key = format!("complete-{task}");
	let completion = Completion::new(task, &key, "done".into(), None);
	let (_, answered) = store
		.complete_from_run(
			&scope,
			task,
			"alice",
			&key,
			&completion,
			Default::default(),
			None,
			&[],
		)
		.await
		.unwrap();
	(completion.message_id, received(&answered))
}

async fn complete(store: &Store, rig: &Rig, task: Uuid) -> (Uuid, String) {
	finish_task(store.clone(), rig.scope.clone(), task).await
}

/// Complete `task` and leave its Fold to the Fold workers. Returns the
/// Completion Message, whose id names the copy the Fold reads.
pub(super) async fn complete_unfolded(rig: &Rig, task: Uuid) -> Uuid {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let completion = complete_in(rig, &mut tx, task).await;
	tx.commit().await.unwrap();
	completion.message_id
}

async fn complete_in(rig: &Rig, tx: &mut Transaction, task: Uuid) -> Completion {
	let key = format!("complete-{task}");
	let completion = Completion::new(task, &key, "done".into(), None);
	rig.store
		.complete_in(
			tx,
			task,
			"alice",
			&key,
			&completion,
			Default::default(),
			None,
			&[],
		)
		.await
		.unwrap();
	completion
}

/// What the Completion Message `id` of `task` says its Fold came to.
pub(super) async fn folded(rig: &Rig, task: Uuid, id: Uuid) -> Option<FoldResult> {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let message = Message::objects()
		.filter(Message::field_id().eq(id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.expect("the Completion Message is stored");
	tx.commit().await.unwrap();
	message.into_completion(task).unwrap().fold
}

async fn message(rig: &Rig, id: Uuid) -> String {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let message = Message::objects()
		.filter(Message::field_id().eq(id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.expect("the Completion Message is stored");
	tx.commit().await.unwrap();
	let completion = &message
		.completion
		.as_ref()
		.expect("it is a Completion Message")
		.0;
	let task = serde_json::from_value(completion["task_id"].clone()).unwrap();
	received(&message.into_completion(task).unwrap())
}

/// A completed child of `parent` whose result adds `path` to the current
/// Space Base, still to be folded into its parent. No sandbox ran for it.
pub(super) async fn finished_child(rig: &Rig, parent: Uuid, path: &str, bytes: &[u8]) -> TaskLayer {
	let lower =
		test_root(async |outside| bases::ensure(outside, &rig.store, "acme", rig.space).await)
			.await
			.unwrap();
	let mut result = files_of(rig, lower.id).await;
	result.insert(path.to_owned(), store_archive(rig, bytes).await);
	child_result(rig, parent, &lower, result).await
}

/// A completed child of `parent` that started from `lower` and leaves
/// `result`, still to be folded into its parent. No sandbox ran for it.
pub(super) async fn child_result(
	rig: &Rig,
	parent: Uuid,
	lower: &SpaceBaseVersion,
	result: Files,
) -> TaskLayer {
	let child = rig.child(parent).await;
	let result = fixtures::store_version(&rig.store, "acme", rig.space, result, false).await;
	let mut layer = new_layer(
		Uuid::new_v4(),
		"acme",
		rig.space,
		child,
		SpaceAncestor {
			id: lower.id,
			seq: None,
		},
		lower,
		None,
		0,
	);
	layer.result_version_id = Some(result.id);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	lifecycle::insert_without_volume(&mut tx, layer)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	complete(&rig.store, rig, child).await;
	layer_row(rig, child)
		.await
		.expect("the child's result waits")
}

/// A Stowed Layer over [`seeded`] whose Stow copy is `bytes`.
pub(super) async fn stowed(rig: &Rig, bytes: &[u8], provenance: bool) -> (Uuid, Uuid, Uuid) {
	seed(rig).await;
	let (task, layer, placed) = placed_layer(rig).await;
	let id = stow(rig, layer, &placed, bytes, provenance).await;
	(task, layer, id)
}

/// [`stowed`] with the copy's tree ready.
pub(super) async fn stowed_ready(rig: &Rig, bytes: &[u8]) -> (Uuid, Uuid, read::ReadyTree) {
	let (task, layer, id) = stowed(rig, bytes, true).await;
	request(rig, layer, id).await;
	drain(rig).await;
	(task, layer, ready(rig, id).await)
}

pub(super) async fn start_stint(store: &Store, task: Uuid) -> Vec<PodNotice> {
	test_root(async |outside| stint::start_task(outside, store, task, "acme", Uuid::new_v4()).await)
		.await
		.unwrap()
}

/// Read `task`'s system changes as the API does: plan in a transaction, then
/// read with none open.
async fn system_changes(
	store: &Store,
	rig: &Rig,
	task: Uuid,
) -> crate::Result<Vec<(String, bool)>> {
	let mut tx = store.control_pool.begin(&rig.scope).await.unwrap();
	let plan = inspection::prepare_system_changes(&mut tx, rig.space, task).await?;
	tx.commit().await.unwrap();
	let changes =
		test_root(async |outside| inspection::finish_system_changes(outside, store, plan).await)
			.await?;
	Ok(changes.into_iter().map(|c| (c.path, c.removed)).collect())
}

/// The files a read of the Stowed `task` lists, and what the read says it
/// read.
pub(super) async fn stowed_read(
	store: &Store,
	rig: &Rig,
	task: Uuid,
) -> (Files, serde_json::Value) {
	let layer = layer_row(rig, task).await.unwrap();
	let (listed, read) = read_saved(store, &layer, &listing()).await;
	let mut files = Files::new();
	for file in listed["matches"].as_array().unwrap() {
		let path = file["path"].as_str().unwrap();
		let input = json!({"path": path, "representation": "metadata"});
		let (found, _) = read_saved(store, &layer, &query("file_read", input)).await;
		let digest = found["metadata"]["digest"].as_str().unwrap();
		files.insert(path.to_owned(), digest.parse().unwrap());
	}
	(files, read)
}

/// A child and a retry start from the files the upper leaves over its base,
/// and restore the symlink, the FIFO, the opaque directory and the whiteout.
#[rstest::rstest]
#[tokio::test]
async fn a_child_and_a_retry_inherit_every_kind_of_member(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let settings = roomy(&rig);
	seed(&rig).await;
	let bytes = every_kind(&rig);
	let (parent, _, _) = ready_parent(&rig, &bytes).await;
	let child = rig.child(parent).await;
	let (attempt, retry) = retried(&rig).await;
	let copy = save_copy(&rig, attempt, &bytes, true).await;
	request(&rig, attempt, copy).await;
	drain(&rig).await;
	let (store, blobs) = counted(&rig).await;

	for task in [child, retry] {
		assert!(place(&store, &rig, task, &settings).await.unwrap().is_ok());
		let row = layer_row(&rig, task).await.unwrap();
		assert_eq!(files_of(&rig, row.base_version_id).await, visible(&rig));
		let layout = layout_of(&rig, row.inherited_version_id.unwrap()).await;
		let dir = format!("work/{}", home(&rig));
		for (path, kind) in [
			(format!("{dir}/a.txt"), "file"),
			(format!("{dir}/link"), "file"),
			(format!("{dir}/dir"), "directory"),
			(format!("{dir}/fresh"), "opaque"),
			(format!("{dir}/gone"), "deleted"),
			(format!("{dir}/sym"), "symlink"),
			(format!("{dir}/pipe"), "fifo"),
			("etc/app.conf".into(), "file"),
			("etc/removed".into(), "deleted"),
		] {
			assert_eq!(layout[&path]["kind"], kind, "{path}");
		}
		assert_eq!(
			layout[&format!("{dir}/link")]["hardlink"],
			format!("{dir}/a.txt")
		);
	}
	assert_clean(&rig, &blobs, &bytes).await;
}

/// A tree shows the files as they were captured. A child of a Layer that was
/// rebased since keeps the Space Base of that capture as its ancestor, so its
/// own Rebase and Fold still see what changed in between.
#[rstest::rstest]
#[tokio::test]
async fn a_child_of_a_rebased_layer_keeps_the_ancestor_its_tree_was_captured_over(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let settings = roomy(&rig);
	let captured = seed(&rig).await;
	let (parent, layer) = running_layer(&rig).await;
	let rest_on = async |version: Uuid, seq: i64| {
		sqlx::query(
			"UPDATE execution_task_layers SET base_version_id = $1, space_ancestor_id = $1, space_ancestor_seq = $2 WHERE id = $3",
		)
		.bind(version)
		.bind(seq)
		.bind(layer)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	};
	rest_on(captured.id, 7).await;
	let copy = save_copy(&rig, layer, &every_kind(&rig), true).await;
	request(&rig, layer, copy).await;
	drain(&rig).await;
	let tree = ready(&rig, copy).await;
	let mut next = seeded(&rig);
	next.insert("shared/new.txt".into(), sha(b"other"));
	let taken = advance(&rig, next, &[b"other"]).await;
	rest_on(taken.id, 9).await;

	let child = rig.child(parent).await;
	assert!(
		place(&rig.store, &rig, child, &settings)
			.await
			.unwrap()
			.is_ok()
	);

	let row = layer_row(&rig, child).await.unwrap();
	assert_eq!(row.base_version_id, tree.effective_work.id);
	assert_eq!(row.space_ancestor_id, Some(captured.id));
	assert_eq!(row.space_ancestor_seq, Some(7));

	// The Layer is back on the version of the capture, which a later Fold brought
	// back: the files left alone are the ones that Fold published.
	rest_on(captured.id, 11).await;
	let child = rig.child(parent).await;
	assert!(
		place(&rig.store, &rig, child, &settings)
			.await
			.unwrap()
			.is_ok()
	);
	let row = layer_row(&rig, child).await.unwrap();
	assert_eq!(row.space_ancestor_id, Some(captured.id));
	assert_eq!(row.space_ancestor_seq, Some(11));
}

/// A Fold publishes the eligible files and deletions of the upper and of a
/// completed child, records what each path was read from, and names what it
/// could not publish. What a child wrote outside the Fold Scope is kept, and
/// a read of the released Layer shows it beside the parent's own such file.
#[rstest::rstest]
#[case::alone(None)]
#[case::with_a_child(Some(true))]
#[case::with_a_child_outside_the_scope(Some(false))]
#[tokio::test]
async fn a_fold_publishes_every_eligible_kind_of_member(
	#[future] database: DatabaseFixture,
	#[case] child_in_scope: Option<bool>,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let dir = home(&rig);
	let bytes = every_kind(&rig);
	let (task, _, _) = stowed_ready(&rig, &bytes).await;
	let mut expected = eligible(&rig);
	match child_in_scope {
		Some(true) => {
			let path = format!("{dir}/child.txt");
			finished_child(&rig, task, &path, b"child").await;
			expected.insert(path, sha(b"child"));
		}
		Some(false) => {
			finished_child(&rig, task, "src/child.rs", b"child").await;
		}
		None => {}
	}
	let (store, blobs) = counted(&rig).await;

	let (id, text) = complete(&store, &rig, task).await;

	assert_eq!(current_files(&rig).await, expected);
	assert_eq!(
		message(&rig, id).await,
		text,
		"the answer is what is stored"
	);
	assert!(text.contains("Aidash notice [fold_conflicts]"), "{text}");
	for special in ["sym", "pipe"] {
		assert!(
			text.contains(&format!("{dir}/{special} (unsupported_file_type)")),
			"{text}"
		);
	}
	assert!(
		text.contains("Aidash notice [not_folded]") && text.contains("\"/work/outside.txt\""),
		"{text}"
	);
	let row = layer_row(&rig, task).await.unwrap();
	assert!(!row.fold_pending);
	assert_eq!(
		row.retained_version_id.is_some(),
		child_in_scope == Some(false)
	);
	if row.retained_version_id.is_some() {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let tree = view::saved_tree(&mut tx, &row).await.unwrap().unwrap();
		tx.commit().await.unwrap();
		let kept = files([
			("outside.txt".into(), b"outside"),
			("src/child.rs".into(), b"child"),
		]);
		assert_eq!(
			tree.digests(&store, &kept.keys().cloned().collect())
				.await
				.unwrap(),
			Some(kept)
		);
	}
	let receipt = row.cleanup_receipt.expect("the Fold left a receipt").0;
	let alpha = sha(b"alpha").to_string();
	assert_eq!(
		receipt[format!("{dir}/a.txt")],
		json!({"digest": alpha, "ctime_ns": CTIME_NS})
	);
	assert_eq!(
		receipt[format!("{dir}/link")]["digest"],
		json!(alpha),
		"a hardlink is a file of its own"
	);
	for deleted in ["gone", "fresh/old.txt"] {
		assert_eq!(
			receipt[format!("{dir}/{deleted}")],
			json!({"digest": null, "ctime_ns": null})
		);
	}
	assert_clean(&rig, &blobs, &bytes).await;
}

/// A rebase takes in a new Space Base under an upper of every kind without
/// touching what the upper shows, and stays pinned when the new base writes
/// where the upper has a whiteout, an opaque directory, a symlink or a FIFO.
#[rstest::rstest]
#[tokio::test]
async fn a_rebase_respects_every_kind_of_member(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let dir = home(&rig);
	let bytes = every_kind(&rig);
	let (task, layer, _) = stowed_ready(&rig, &bytes).await;
	let mut next = seeded(&rig);
	next.insert("shared/new.txt".into(), sha(b"other"));
	let taken = advance(&rig, next.clone(), &[b"other"]).await;
	let (store, blobs) = counted(&rig).await;

	assert_eq!(start_stint(&store, task).await, Vec::<PodNotice>::new());

	let rebased = rig.rows(layer).await.layer;
	assert_eq!(rebased.space_ancestor_id, Some(taken.id));
	assert_eq!(files_of(&rig, rebased.base_version_id).await, next);
	assert_eq!(
		rebased.patch_version_id, None,
		"the upper needs no patch over the new base"
	);

	let covered = ["gone", "fresh/other.txt", "sym", "pipe"];
	for path in covered {
		next.insert(format!("{dir}/{path}"), sha(b"covered"));
	}
	advance(&rig, next, &[b"covered"]).await;
	let notices = start_stint(&store, task).await;
	let [notice] = notices.as_slice() else {
		panic!("expected one notice, got {notices:?}");
	};
	assert!(
		matches!(notice, PodNotice::RebaseConflicts { .. }),
		"{notice:?}"
	);
	for path in covered {
		assert!(
			notice
				.notice()
				.render()
				.contains(&format!("{dir}/{path} (file_directory)")),
			"{notice:?}"
		);
	}
	let pinned = rig.rows(layer).await.layer;
	assert_eq!(pinned.base_version_id, rebased.base_version_id);
	assert_eq!(pinned.space_ancestor_id, rebased.space_ancestor_id);
	assert_clean(&rig, &blobs, &bytes).await;
}

/// A saved copy shows its system changes, a read of it lists its work files,
/// and its restore size is the one its tree verified: the file bytes, with a
/// hardlinked file counted once.
#[rstest::rstest]
#[tokio::test]
async fn inspection_a_stowed_read_and_restore_sizing_agree_on_every_kind_of_member(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let bytes = every_kind(&rig);
	let (task, layer, tree) = stowed_ready(&rig, &bytes).await;
	let (store, blobs) = counted(&rig).await;

	assert_eq!(
		system_changes(&store, &rig, task).await.unwrap(),
		[
			("/etc/app.conf".to_owned(), false),
			("/etc/removed".to_owned(), true)
		]
	);
	let (read_files, read) = stowed_read(&store, &rig, task).await;
	assert_eq!(read_files, visible(&rig));
	assert_eq!(
		read["version"],
		json!(tree.effective_work.id),
		"one recorded version holds exactly these files"
	);

	let row = checkpoint(&rig, layer, tree.checkpoint).await;
	assert_eq!(row.restore_uncompressed_bytes, Some(EVERY_KIND_BYTES));
	let slot = rig.rows(layer).await.layer;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let source = fold::restore_source(&mut tx, &slot).await.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(
		source,
		fold::RestoreSource::Bytes(Some(EVERY_KIND_BYTES)),
		"the size comes from the tree, not from the stored archive"
	);
	let draft = Draft::new(&store, "acme").await.unwrap();
	assert_eq!(
		test_root(async |outside| fold::restore_bytes(
			outside,
			&draft,
			&source,
			&Files::new(),
			None,
			&BTreeMap::new()
		)
		.await)
		.await
		.unwrap(),
		Some(EVERY_KIND_BYTES)
	);
	assert_clean(&rig, &blobs, &bytes).await;
}

/// The Rig's store with the profile of a Runner that never answers.
pub(super) fn with_runner(rig: &Rig) -> Store {
	let mut store = rig.store.clone();
	Arc::make_mut(&mut store.capabilities.0).runner = Some(
		serde_json::from_value(json!({
			"image": rig.settings.image,
			"endpoint": "https://runner.invalid",
			"namespace": "sandbox",
			"runtime_class": "gvisor",
		}))
		.unwrap(),
	);
	store
}

/// A Stowed Layer comes back on a volume sized for what its ready tree
/// restores and the patch waiting to be installed, not for its archive. An
/// archive above the ceiling asks for that tree and waits instead of being
/// refused.
#[rstest::rstest]
#[tokio::test]
async fn a_stowed_layer_is_placed_for_what_its_tree_and_patch_restore(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, saved) = stowed(&rig, &home_only(), true).await;
	give_patch(&rig, layer).await;
	// An archive too large for the 20 GiB ceiling, of a tree that is not, and a
	// patch that writes 2 GiB.
	let pool = rig.store.pool.fixture_driver();
	sqlx::query(
		"UPDATE execution_task_layers SET restore_bytes = $1,
		 boot_patch = boot_patch || jsonb_build_object('restore_bytes', $2::bigint) WHERE id = $3",
	)
	.bind(100_i64 << 30)
	.bind(2_i64 << 30)
	.bind(layer)
	.execute(pool)
	.await
	.unwrap();
	let store = with_runner(&rig);
	cluster::observe(
		&store,
		std::time::Instant::now(),
		&json!({
			"adaptive": true,
			"unit_bytes": 1_u64 << 30,
			"minimum_bytes": 1_u64 << 30,
			"largest_free_bytes": 64_u64 << 30,
			"layers": [],
		}),
	);

	let outcome = place(&store, &rig, task, &roomy(&rig)).await.unwrap();
	assert!(
		matches!(outcome, Err(PlacementWait::Checkpoint(Some(id))) if id == saved),
		"the archive's size alone refuses nothing"
	);
	drain(&rig).await;
	ready(&rig, saved).await;
	sqlx::query(
		"UPDATE execution_layer_checkpoints SET restore_uncompressed_bytes = $1 WHERE id = $2",
	)
	.bind((4_i64 << 30) - (1 << 20))
	.bind(saved)
	.execute(pool)
	.await
	.unwrap();

	let placed = place(&store, &rig, task, &roomy(&rig))
		.await
		.unwrap()
		.unwrap();

	// Half as much again as the 6 GiB restored, in whole GiB.
	assert_eq!(placed.capacity.storage_bytes, 9 << 30);
}

/// A patch no mount installed yet lies over the copy that lacks it: a Stowed
/// read shows it, a rebase carries it to the next mount until the base has the
/// same file, and inspection, which lists the system files the Task changed,
/// has nothing to say about it.
#[rstest::rstest]
#[tokio::test]
async fn an_uninstalled_patch_means_the_same_to_every_consumer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let bytes = home_only();
	let (task, layer, tree) = stowed_ready(&rig, &bytes).await;
	let patched = give_patch(&rig, layer).await;
	let before = rig.rows(layer).await.layer.patch_version_id;
	let (store, blobs) = counted(&rig).await;
	let mut shown = seeded(&rig);
	shown.insert("patched.txt".into(), patched);

	let (read_files, read) = stowed_read(&store, &rig, task).await;
	assert_eq!(read_files, shown);
	assert_eq!(
		read["version"],
		json!(null),
		"no recorded version holds the patched files"
	);
	assert_eq!(read["composed_of"]["checkpoint"], json!(tree.checkpoint));
	assert_eq!(read["composed_of"]["patch"], json!(before));
	assert_eq!(
		system_changes(&store, &rig, task).await.unwrap(),
		[("/home/.profile".to_owned(), false)]
	);

	let mut next = seeded(&rig);
	next.insert("shared/new.txt".into(), sha(b"other"));
	advance(&rig, next.clone(), &[b"other"]).await;
	assert_eq!(start_stint(&store, task).await, Vec::<PodNotice>::new());
	let rebased = rig.rows(layer).await.layer;
	assert_eq!(files_of(&rig, rebased.base_version_id).await, next);
	assert_ne!(rebased.patch_version_id, before);
	let patch = files_of(&rig, rebased.patch_version_id.unwrap()).await;
	let paths: serde_json::Value = serde_json::from_slice(
		&fold::blob(&rig.store, "acme", patch["paths.json"], 1 << 20)
			.await
			.unwrap(),
	)
	.unwrap();
	assert_eq!(paths, json!({"patched.txt": patched.to_string()}));

	// Once the base has the patch's file, a later base decides it.
	for contents in [b"patched".as_slice(), b"newer"] {
		next.insert("patched.txt".into(), sha(contents));
		advance(&rig, next.clone(), &[contents]).await;
		assert_eq!(start_stint(&store, task).await, Vec::<PodNotice>::new());
		let row = rig.rows(layer).await.layer;
		assert_eq!(row.patch_version_id, None);
		assert_eq!(files_of(&rig, row.base_version_id).await, next);
	}

	complete(&store, &rig, task).await;
	assert!(
		layer_row(&rig, task)
			.await
			.is_none_or(|row| !row.fold_pending)
	);
	assert_eq!(current_files(&rig).await, next);
	assert_clean(&rig, &blobs, &bytes).await;
}

/// While a Fold uploads, the completion already stands and nothing of the
/// Space is locked. A base published meanwhile is merged, not overwritten.
#[rstest::rstest]
#[tokio::test]
async fn a_fold_holds_no_lock_while_it_uploads_and_merges_a_base_published_meanwhile(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let bytes = every_kind(&rig);
	let (task, _, _) = stowed_ready(&rig, &bytes).await;
	let (store, blobs) = counted(&rig).await;
	let mut other = seeded(&rig);
	other.insert("shared/other.txt".into(), sha(b"other"));

	unlocked_while_held(
		&rig.store,
		rig.space,
		blobs.hold(Op::Write),
		finish_task(store, rig.scope.clone(), task),
		async {
			assert_eq!(
				crate::database::test_root(async |outside| rig
					.store
					.task(outside, &rig.scope, task)
					.await)
				.await
				.unwrap()
				.status,
				aidash_domain::TaskStatus::Completed
			);
			advance(&rig, other, &[b"other"]).await;
		},
	)
	.await;

	let mut expected = eligible(&rig);
	expected.insert("shared/other.txt".into(), sha(b"other"));
	assert_eq!(current_files(&rig).await, expected);
	assert_clean(&rig, &blobs, &bytes).await;
}

/// Folds run on workers of their own. While the blob store holds one Fold's
/// upload, trees are still built, Layer events and commands still move, and
/// the other Fold worker folds the next Layer instead of the same one.
#[rstest::rstest]
#[tokio::test]
async fn a_held_fold_upload_leaves_every_other_loop_free(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, _) = stowed_ready(&rig, &every_kind(&rig)).await;
	let (other, next) = running_layer(&rig).await;
	let pending = async |layer| rig.rows(layer).await.layer.fold_pending;
	complete_unfolded(&rig, task).await;
	let copy = complete_unfolded(&rig, other).await;
	upload_copy(&rig, next, copy, &archive(b"other"), true).await;
	for layer in [layer, next] {
		assert!(pending(layer).await);
	}
	let (store, blobs) = counted(&rig).await;

	unlocked_while_held(
		&rig.store,
		rig.space,
		blobs.hold(Op::Write),
		async move {
			test_root(async |outside| events::folds(outside, &store).await)
				.await
				.unwrap()
		},
		async {
			let (_stop, stopping) = watch::channel(false);
			assert!(
				test_root(async |outside| once(outside, &rig.store, FAST, &stopping).await)
					.await
					.unwrap()
			);
			ready(&rig, copy).await;
			assert!(pending(next).await, "the Materializer folds nothing");
			test_root(async |outside| outbox::run(outside, &rig.store).await)
				.await
				.unwrap();
			test_root(async |outside| events::deliver(outside, &rig.store).await)
				.await
				.unwrap();
			assert!(pending(next).await, "nor do the Layer events and commands");
			test_root(async |outside| events::folds(outside, &rig.store).await)
				.await
				.unwrap();
			assert!(!pending(next).await);
			assert!(pending(layer).await, "the held Fold is not run twice");
		},
	)
	.await;

	// The held Fold merged the base the other one published meanwhile.
	assert!(!pending(layer).await);
	assert_eq!(current_files(&rig).await, eligible(&rig));
}

/// What happens to a Run while its Stint Rebase uploads.
#[derive(Clone, Copy, Debug)]
enum Meanwhile {
	Nothing,
	TakenOver,
	Lost(Lost),
}

/// A Stint Rebase locks nothing of the Space while it uploads. A worker that
/// lost its lease meanwhile, and one whose Run lost its authority, record
/// nothing: the next one starts from the same Layer and the same waiting
/// results.
#[rstest::rstest]
#[case::alone(Meanwhile::Nothing)]
#[case::taken_over(Meanwhile::TakenOver)]
#[case::space_lost(Meanwhile::Lost(Lost::Space))]
#[case::run_revoked(Meanwhile::Lost(Lost::Run))]
#[case::thread_unreadable(Meanwhile::Lost(Lost::Read))]
#[case::grant_gone(Meanwhile::Lost(Lost::Grant))]
#[tokio::test]
async fn a_rebase_holds_no_lock_while_it_uploads(
	#[future] database: DatabaseFixture,
	#[case] meanwhile: Meanwhile,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let bytes = every_kind(&rig);
	let (task, layer, _) = stowed_ready(&rig, &bytes).await;
	// The rebased lower is the new Space Base, stored already. A child's
	// result makes the rebase upload a patch.
	let child = finished_child(&rig, task, "shared/child.txt", b"child").await;
	finished_child(&rig, task, "shared/again.txt", b"child").await;
	let mut next = seeded(&rig);
	next.insert("shared/new.txt".into(), sha(b"other"));
	advance(&rig, next.clone(), &[b"other"]).await;
	let (store, blobs) = counted(&rig).await;
	let claim = rig.leased(task).await;
	let held = claim.claim.clone();
	let before = rig.rows(layer).await.layer;

	let started = unlocked_while_held(
		&rig.store,
		rig.space,
		blobs.hold(Op::Write),
		async move {
			test_root(async |outside| stint::start(outside, &store, task, "acme", &held).await)
				.await
		},
		async {
			match meanwhile {
				Meanwhile::Nothing => {}
				Meanwhile::TakenOver => rig.take_over(&claim).await,
				Meanwhile::Lost(lost) => rig.lose(&claim, lost).await,
			}
		},
	)
	.await;

	if !matches!(meanwhile, Meanwhile::Nothing) {
		assert!(
			match (&started, meanwhile) {
				(Err(crate::Error::Conflict(reason)), Meanwhile::TakenOver) =>
					reason == "worker lease lost",
				(Err(error), Meanwhile::Lost(_)) => error.is_forbidden(),
				_ => false,
			},
			"{started:?}"
		);
		assert_eq!(rig.rows(layer).await.layer, before);
		assert_eq!(
			layer_row(&rig, child.task_id)
				.await
				.unwrap()
				.result_version_id,
			child.result_version_id
		);
		assert_clean(&rig, &blobs, &bytes).await;
		return;
	}
	assert_eq!(started.unwrap(), Vec::<PodNotice>::new());
	let rebased = rig.rows(layer).await.layer;
	assert_eq!(files_of(&rig, rebased.base_version_id).await, next);
	let patch = files_of(&rig, rebased.patch_version_id.unwrap()).await;
	assert!(patch.values().any(|digest| *digest == sha(b"child")));
	// The patch holds the content once, and installing it writes two files.
	assert_eq!(rebased.boot_patch.unwrap().0["restore_bytes"], 10);
	assert_clean(&rig, &blobs, &bytes).await;
}

/// A publication locks nothing of the Space while it uploads. One that lost
/// to another publication says so and gives its reservations back.
#[rstest::rstest]
#[case::alone(false)]
#[case::overtaken(true)]
#[tokio::test]
async fn a_publication_holds_no_lock_while_it_uploads(
	#[future] database: DatabaseFixture,
	#[case] overtaken: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let before = seed(&rig).await;
	let next = files([("shared/published.txt".into(), b"published")]);
	store_archive(&rig, b"published").await;
	let manifest = SpaceBaseManifest::new(next.clone()).unwrap();
	let (store, blobs) = counted(&rig).await;
	let (space, expected) = (rig.space, before.digest.parse().unwrap());
	let other = files([("shared/other.txt".into(), b"other")]);

	let published = unlocked_while_held(
		&rig.store,
		rig.space,
		blobs.hold(Op::Write),
		async move {
			test_root(async |outside| {
				store
					.publish(outside, "acme", space, Some(expected), &manifest)
					.await
			})
			.await
		},
		async {
			if overtaken {
				advance(&rig, other.clone(), &[b"other"]).await;
			}
		},
	)
	.await;

	if overtaken {
		assert!(
			matches!(published, Err(aidash_application::Error::Conflict(_))),
			"{published:?}"
		);
		assert_eq!(current_files(&rig).await, other);
	} else {
		published.unwrap();
		assert_eq!(current_files(&rig).await, next);
	}
	assert_clean(&rig, &blobs, b"no archive").await;
}

/// An inspection of a saved copy locks nothing while the blob store is slow.
#[rstest::rstest]
#[tokio::test]
async fn an_inspection_holds_no_lock_while_it_reads(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Arc::new(Rig::new(&db, None).await);
	let bytes = every_kind(&rig);
	let (task, _, _) = stowed_ready(&rig, &bytes).await;
	let (store, blobs) = counted(&rig).await;
	let reader = rig.clone();

	let changes = unlocked_while_held(
		&rig.store,
		rig.space,
		blobs.hold(Op::Read),
		async move { system_changes(&store, &reader, task).await },
		async {},
	)
	.await
	.unwrap();

	assert_eq!(changes.len(), 2);
	assert_clean(&rig, &blobs, &bytes).await;
}

/// An inspection of a copy whose tree is not built asks for it once and is
/// retried; one whose tree never will be fails for good.
#[rstest::rstest]
#[case::derivable(true)]
#[case::legacy(false)]
#[tokio::test]
async fn an_inspection_waits_for_its_tree_or_fails_with_it(
	#[future] database: DatabaseFixture,
	#[case] derivable: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let bytes = every_kind(&rig);
	let (task, layer, id) = stowed(&rig, &bytes, derivable).await;
	let (store, blobs) = counted(&rig).await;

	for _ in 0..2 {
		match system_changes(&store, &rig, task).await {
			Err(crate::Error::TaskPodCapacityPending(pending)) => assert!(
				pending.reason.contains("CHECKPOINT_TREE_PENDING"),
				"{}",
				pending.reason
			),
			other => panic!("expected a pending inspection, got {other:?}"),
		}
		assert_eq!(materialize_commands(&rig).await.len(), 1);
	}
	assert_clean(&rig, &blobs, &bytes).await;
	drain(&rig).await;

	let answer = system_changes(&store, &rig, task).await;
	if derivable {
		assert_eq!(answer.unwrap().len(), 2);
	} else {
		match answer {
			Err(crate::Error::Conflict(message)) => {
				assert!(message.contains("CHECKPOINT_TREE_FAILED"), "{message}");
			}
			other => panic!("expected a terminal failure, got {other:?}"),
		}
		assert!(materialize_commands(&rig).await.is_empty());
		assert_eq!(
			checkpoint(&rig, layer, id).await.state,
			CheckpointState::Saved.as_str()
		);
	}
}

/// A Task that completes before its copy's tree exists is completed all the
/// same; the Materializer folds it once the tree is ready.
#[rstest::rstest]
#[tokio::test]
async fn a_pending_fold_settles_once_its_tree_is_ready(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let (task, layer) = running_layer(&rig).await;

	let (id, text) = complete(&rig.store, &rig, task).await;
	assert_eq!(text, "done");
	upload_copy(&rig, layer, id, &every_kind(&rig), true).await;
	assert!(rig.rows(layer).await.layer.fold_pending);
	assert!(matches!(tree(&rig, id).await, read::TreeStatus::Pending));
	assert_eq!(current_files(&rig).await, seeded(&rig));

	drain(&rig).await;

	assert!(!rig.rows(layer).await.layer.fold_pending);
	assert_eq!(current_files(&rig).await, eligible(&rig));
	assert!(
		message(&rig, id)
			.await
			.contains("Aidash notice [not_folded]")
	);
}

/// An upper from before [`every_kind`]: the Task has only drafted `a.txt`.
fn drafted(rig: &Rig) -> Vec<u8> {
	let mut out = Vec::new();
	let path = format!("work/{}/a.txt", home(rig));
	member(&mut out, &path, b'0', b"draft", "");
	finish(out)
}

/// A Fold reads the copy its Task's completion asked for. One that was asked
/// for earlier lacks what the Task wrote since, whether it was saved before the
/// completion or is saved after it (#2710).
#[rstest::rstest]
#[case::saved_before(true, false)]
#[case::saved_after(false, false)]
#[case::into_a_parent(true, true)]
#[tokio::test]
async fn a_fold_never_reads_a_copy_from_before_its_completion(
	#[future] database: DatabaseFixture,
	#[case] saved_before: bool,
	#[case] into_a_parent: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let root = rig.task().await;
	let task = if into_a_parent {
		rig.child(root).await
	} else {
		root
	};
	let (layer, _) = run_layer(&rig, task).await;
	// A child hands its files to its parent, any other Task to the Space Base.
	let outcome = async || match rig.rows(layer).await.layer.result_version_id {
		Some(result) => files_of(&rig, result).await,
		None => current_files(&rig).await,
	};
	let draft = drafted(&rig);
	let early = Uuid::new_v4();
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, Event::CopyNeeded { id: early }, now).await;
	if saved_before {
		upload_copy(&rig, layer, early, &draft, true).await;
	}

	let (id, _) = complete(&rig.store, &rig, task).await;

	if !saved_before {
		upload_copy(&rig, layer, early, &draft, true).await;
	}
	request(&rig, layer, early).await;
	drain(&rig).await;
	ready(&rig, early).await;
	assert!(rig.rows(layer).await.layer.fold_pending);
	assert_eq!(folded(&rig, task, id).await, None);
	assert_eq!(outcome().await, seeded(&rig));

	upload_copy(&rig, layer, id, &every_kind(&rig), true).await;
	drain(&rig).await;
	assert!(!rig.rows(layer).await.layer.fold_pending);
	assert_eq!(outcome().await, eligible(&rig));
}

/// A Task may complete while its Layer is being saved. No other copy is asked
/// for then: its Fold reads the final one, before the volume is gone.
#[rstest::rstest]
#[tokio::test]
async fn a_layer_that_was_being_saved_is_folded_from_its_final_copy(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let (task, layer) = running_layer(&rig).await;
	let early = save_copy(&rig, layer, &drafted(&rig), true).await;
	request(&rig, layer, early).await;
	let now = lifecycle::clock(Utc::now());
	let saving = rig.step(layer, Event::Wait, now).await.step.slot.layer;
	assert_eq!(saving.state, LayerState::Saving);

	complete_unfolded(&rig, task).await;
	drain(&rig).await;
	ready(&rig, early).await;
	assert!(rig.rows(layer).await.layer.fold_pending);

	let last = CheckpointKey::Final(saving.task_generation);
	upload(&rig, layer, last, &every_kind(&rig), true).await;
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Releasing);
	// The first pass asks for the tree of that copy, the second one reads it.
	drain(&rig).await;
	assert!(rig.rows(layer).await.layer.fold_pending);
	drain(&rig).await;
	assert!(!rig.rows(layer).await.layer.fold_pending);
	assert_eq!(current_files(&rig).await, eligible(&rig));
}

/// What the gate in front of `task`'s completion prepares now.
async fn look(rig: &Rig, task: &Task) -> crate::Result<fold::gate::Prepared> {
	test_root(async |outside| {
		fold::gate::build(outside, &rig.store, &rig.scope, "acme", rig.space, task).await
	})
	.await
}

async fn waits(rig: &Rig, task: &Task) -> bool {
	matches!(look(rig, task).await, Err(crate::Error::TransactionPending))
}

/// Complete `task` with what an earlier [`look`] prepared, as its Run does.
async fn commit(rig: &Rig, task: &Task, prepared: &fold::gate::Prepared) -> crate::Result<()> {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	prepared.lock(&mut tx).await.unwrap();
	let mut completion = complete_in(rig, &mut tx, task.id).await;
	prepared
		.commit(&rig.store, &mut tx, task, &mut completion)
		.await?;
	tx.commit().await.unwrap();
	Ok(())
}

async fn stored(rig: &Rig, task: Uuid) -> Task {
	test_root(async |outside| rig.store.task(outside, &rig.scope, task).await)
		.await
		.unwrap()
}

/// The gate looks at what a Layer holds once no sandbox writes to it, of the
/// Task itself and of the parent its files go into. It neither looks at an older
/// copy in its place nor asks for one: the Fold must find no copy named after its
/// completion that was taken before the completion (#2710).
#[rstest::rstest]
#[case::of_the_task(false)]
#[case::of_its_parent(true)]
#[tokio::test]
async fn the_gate_never_looks_at_a_copy_from_before_the_completion(
	#[future] database: DatabaseFixture,
	#[case] of_its_parent: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let (owner, layer, placed) = placed_layer(&rig).await;
	let early = save_copy(&rig, layer, &drafted(&rig), true).await;
	request(&rig, layer, early).await;
	drain(&rig).await;
	ready(&rig, early).await;
	let id = if of_its_parent {
		rig.child(owner).await
	} else {
		owner
	};
	let task = stored(&rig, id).await;

	assert!(waits(&rig, &task).await, "the sandbox still runs");
	let copies: Vec<_> = rig
		.rows(layer)
		.await
		.checkpoints
		.iter()
		.map(|row| row.id)
		.collect();
	assert_eq!(copies, [early], "the gate asks for no copy");
	stow(&rig, layer, &placed, &every_kind(&rig), true).await;
	assert!(
		waits(&rig, &task).await,
		"the tree of its last copy is not built yet"
	);
	drain(&rig).await;

	let candidate = look(&rig, &task).await.unwrap();
	commit(&rig, &task, &candidate).await.unwrap();
	candidate.release().await;
	let expected = if of_its_parent {
		seeded(&rig)
	} else {
		eligible(&rig)
	};
	assert_eq!(current_files(&rig).await, expected);
}

/// A parent may be resumed in another Pod between two looks at one completion of
/// its child. The next look waits for what the parent wrote there, and what an
/// earlier look prepared completes the child no more.
#[rstest::rstest]
#[tokio::test]
async fn the_gate_never_looks_at_a_copy_from_before_the_parent_resumed(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (parent, layer, _) = stowed(&rig, &drafted(&rig), true).await;
	let child = rig.child(parent).await;
	let child = stored(&rig, child).await;
	let refused = async |prepared: &fold::gate::Prepared| {
		matches!(
			commit(&rig, &child, prepared).await,
			Err(crate::Error::TransactionPending)
		)
	};
	assert!(
		waits(&rig, &child).await,
		"the tree of the parent's copy is not built yet"
	);
	drain(&rig).await;
	let before = look(&rig, &child).await.unwrap();

	let (_, placed) = run_layer(&rig, parent).await;
	assert!(waits(&rig, &child).await, "the parent may write again");
	assert!(refused(&before).await, "the parent may write again");
	stow(&rig, layer, &placed, &every_kind(&rig), true).await;
	assert!(
		waits(&rig, &child).await,
		"the tree of the parent's new copy is not built yet"
	);
	drain(&rig).await;
	assert!(refused(&before).await, "the parent has written since");
	before.release().await;

	let after = look(&rig, &child).await.unwrap();
	commit(&rig, &child, &after).await.unwrap();
	after.release().await;
}

/// A Fold whose tree will never be built ends: the Completion Message says
/// why, the base stays, the checkpoint stays saved and a child's result is
/// kept.
#[rstest::rstest]
#[tokio::test]
async fn a_fold_without_a_tree_ends_with_a_notice_and_keeps_every_result(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let (task, layer) = running_layer(&rig).await;
	let child = finished_child(&rig, task, "shared/child.txt", b"child").await;
	let (id, _) = complete(&rig.store, &rig, task).await;
	upload_copy(&rig, layer, id, &every_kind(&rig), false).await;

	drain(&rig).await;

	assert!(matches!(tree(&rig, id).await, read::TreeStatus::Failed(_)));
	let text = message(&rig, id).await;
	assert!(
		text.contains("its changes were not folded") && text.contains("legacy_unreconstructable"),
		"{text}"
	);
	assert!(!rig.rows(layer).await.layer.fold_pending);
	assert_eq!(
		checkpoint(&rig, layer, id).await.state,
		CheckpointState::Saved.as_str()
	);
	assert_eq!(current_files(&rig).await, seeded(&rig));
	let kept = layer_row(&rig, child.task_id)
		.await
		.expect("the child's result is kept");
	assert_eq!(kept.result_version_id, child.result_version_id);
	assert_eq!(kept.result_parked, Some(true));
	collect(&rig).await;
	assert!(version_exists(&rig, child.result_version_id.unwrap()).await);

	// Maintenance has nothing left to retry and adds no second notice.
	test_root(async |outside| events::folds(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(message(&rig, id).await, text);
}

/// A completed Task whose files are gone before any copy was saved, because a
/// person discarded the Layer that could not be saved or because its volume
/// vanished, published nothing. Its Fold says so, and so does its parent's.
#[rstest::rstest]
#[case::discarded(true, "was discarded")]
#[case::lost(false, "volume vanished")]
#[tokio::test]
async fn a_fold_whose_files_are_gone_is_refused_and_told_to_the_parent(
	#[future] database: DatabaseFixture,
	#[case] discarded: bool,
	#[case] why: &str,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let parent = rig.task().await;
	let child = rig.child(parent).await;
	let (layer, placed) = rig.place(child).await;
	let mut now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	let (child_message, _) = complete(&rig.store, &rig, child).await;
	let (parent_message, _) = complete(&rig.store, &rig, parent).await;
	assert!(rig.rows(layer).await.layer.fold_pending);

	let saving = rig
		.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	let generation = saving.step.slot.layer.task_generation;
	if discarded {
		let copy = saving
			.step
			.slot
			.checkpoints
			.iter()
			.map(|copy| copy.key)
			.find(|key| matches!(key, CheckpointKey::Final(_)))
			.expect("the final copy is taken from the live Draining Pod");
		for attempt in 1..=SAVE_ATTEMPTS {
			let failed = Event::SaveFailed {
				task_generation: generation,
				checkpoint: copy,
				counted: true,
			};
			rig.step(layer, failed, now).await;
			if attempt == SAVE_ATTEMPTS {
				break;
			}
			// The Pod keeps its lease while the next attempt waits.
			let retry = now + save_backoff(attempt);
			while now < retry {
				now = retry.min(now + chrono::Duration::seconds(20));
				rig.step(layer, observed(&placed, started("claim-1"), now), now)
					.await;
			}
			rig.step(layer, Event::Tick, now).await;
		}
		assert_eq!(rig.slot(layer).await.layer.state, LayerState::Unsaved);
		test_root(async |outside| events::folds(outside, &rig.store).await)
			.await
			.unwrap();
		assert!(
			rig.rows(layer).await.layer.fold_pending,
			"it can still be saved again"
		);
		rig.step(layer, Event::Discard, now).await;
		let gone = rig
			.step(
				layer,
				observed(
					&placed,
					ObservationKind::PodGone {
						uid: "uid-1".into(),
						reason: PodEndReason::Stopped,
					},
					now,
				),
				now,
			)
			.await;
		let generation = gone.step.slot.layer.task_generation;
		rig.step(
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
	} else {
		let gone = ObservationKind::VolumeGone {
			claim_uid: Some("claim-1".into()),
		};
		rig.step(layer, layer_report(layer, generation, gone), now)
			.await;
		assert!(rig.rows(layer).await.layer.lost);
	}

	// The child's Fold ends first; its parent's waited for it.
	test_root(async |outside| events::folds(outside, &rig.store).await)
		.await
		.unwrap();
	test_root(async |outside| events::folds(outside, &rig.store).await)
		.await
		.unwrap();

	assert!(!rig.rows(layer).await.layer.fold_pending);
	let result = folded(&rig, child, child_message).await;
	assert!(
		matches!(&result, Some(FoldResult::Refused(reason)) if reason.contains(why)),
		"{result:?}"
	);
	let text = message(&rig, child_message).await;
	assert!(text.contains("its changes were not folded"), "{text}");
	let result = folded(&rig, parent, parent_message).await;
	assert!(
		matches!(
			&result,
			Some(FoldResult::ParticipantFailed(reason))
				if reason.contains(&child.to_string()) && reason.contains(why)
		),
		"{result:?}"
	);
	assert_eq!(current_files(&rig).await, seeded(&rig));
}

/// A Layer that lost an earlier volume and started afresh is copied from its
/// new one like any other, instead of being completed without its files.
#[rstest::rstest]
#[tokio::test]
async fn a_layer_that_started_afresh_after_a_loss_is_folded(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let (task, layer) = running_layer(&rig).await;
	sqlx::query("UPDATE execution_task_layers SET lost = true WHERE id = $1")
		.bind(layer)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();

	let (id, _) = complete(&rig.store, &rig, task).await;

	let rows = rig.rows(layer).await;
	assert!(rows.layer.fold_pending);
	assert_eq!(
		rows.checkpoints.len(),
		1,
		"a copy of the volume is asked for"
	);
	assert_eq!(folded(&rig, task, id).await, None);
}

/// A Layer that lost its volume and was placed again has asked for a new one.
/// Until a sandbox mounts it there is nothing to copy, so completing then
/// reports the loss, to its parent too.
#[rstest::rstest]
#[tokio::test]
async fn a_loss_is_told_when_the_new_volume_was_never_mounted(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let parent = rig.task().await;
	let child = rig.child(parent).await;
	let (layer, _) = rig.place(child).await;
	sqlx::query("UPDATE execution_task_layers SET lost = true WHERE id = $1")
		.bind(layer)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	let placed = rig.rows(layer).await.layer;
	assert!(placed.lost && placed.has_volume && placed.claim_uid.is_none());

	let (child_message, _) = complete(&rig.store, &rig, child).await;
	let (parent_message, _) = complete(&rig.store, &rig, parent).await;
	// The child's Fold ends first; its parent's waited for it.
	test_root(async |outside| events::folds(outside, &rig.store).await)
		.await
		.unwrap();
	test_root(async |outside| events::folds(outside, &rig.store).await)
		.await
		.unwrap();

	assert!(!rig.rows(layer).await.layer.fold_pending);
	let result = folded(&rig, child, child_message).await;
	assert!(
		matches!(&result, Some(FoldResult::Refused(reason)) if reason.contains("volume vanished")),
		"{result:?}"
	);
	let result = folded(&rig, parent, parent_message).await;
	assert!(
		matches!(
			&result,
			Some(FoldResult::ParticipantFailed(reason))
				if reason.contains(&child.to_string()) && reason.contains("volume vanished")
		),
		"{result:?}"
	);
	assert_eq!(current_files(&rig).await, seeded(&rig));
}

/// A child's result that a Stint laid as a patch for a volume no sandbox has
/// mounted yet is folded with the Task: it is written nowhere else.
#[rstest::rstest]
#[tokio::test]
async fn a_patch_for_a_volume_never_mounted_is_folded(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	// The Pod ends before it mounts the volume: no Pod keeps the Stint waiting.
	let now = lifecycle::clock(Utc::now());
	let lost = ObservationKind::PodGone {
		uid: "uid-1".into(),
		reason: PodEndReason::Lost,
	};
	rig.step(layer, observed(&placed, lost, now), now).await;
	let path = format!("{}/child.txt", home(&rig));
	finished_child(&rig, task, &path, b"child").await;
	assert_eq!(start_stint(&rig.store, task).await, Vec::<PodNotice>::new());
	let patched = rig.rows(layer).await.layer;
	assert!(patched.has_volume && patched.claim_uid.is_none());
	assert!(patched.patch_version_id.is_some());

	let (id, _) = complete(&rig.store, &rig, task).await;
	test_root(async |outside| events::folds(outside, &rig.store).await)
		.await
		.unwrap();

	assert_eq!(folded(&rig, task, id).await, Some(FoldResult::Published));
	let mut expected = seeded(&rig);
	expected.insert(path, sha(b"child"));
	assert_eq!(current_files(&rig).await, expected);
}

/// A full batch of Folds whose copies or trees are still to come does not keep
/// maintenance from the one that can be folded.
#[rstest::rstest]
#[tokio::test]
async fn folds_that_have_to_wait_take_no_slot_of_the_batch(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let base = seed(&rig).await;
	let (task, layer) = running_layer(&rig).await;
	let copy = save_copy(&rig, layer, &home_only(), true).await;
	request(&rig, layer, copy).await;
	let pending = checkpoint(&rig, layer, copy).await;
	drain(&rig).await;
	ready(&rig, copy).await;
	let built = checkpoint(&rig, layer, copy).await;
	let mut waiting = Vec::new();
	for n in 0..events::BATCH {
		let owner = rig.task().await;
		let mut row = new_layer(
			Uuid::new_v4(),
			"acme",
			rig.space,
			owner,
			SpaceAncestor {
				id: base.id,
				seq: None,
			},
			&base,
			None,
			0,
		);
		row.fold_pending = true;
		row.last_active_at = Utc::now() - chrono::Duration::hours(1);
		// The first of every three completed on its volume, and only a copy from
		// before is saved.
		let mut tree = if n % 3 == 0 { &built } else { &pending }.clone();
		tree.id = Uuid::new_v4();
		tree.layer_id = row.id;
		if n % 3 == 1 {
			tree.materialization_state = MaterializationState::QuotaBlocked.as_str().into();
		}
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let row = lifecycle::insert_without_volume(&mut tx, row)
			.await
			.unwrap();
		LayerCheckpoint::objects()
			.insert_with_executor(&mut *tx, &tree)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		if n % 3 == 0 {
			sqlx::query(
				"UPDATE execution_task_layers SET state = 'active', has_volume = true, claim_uid = 'claim' WHERE id = $1",
			)
			.bind(row.id)
			.execute(rig.store.pool.fixture_driver())
			.await
			.unwrap();
		}
		waiting.push(row.id);
	}
	let id = complete_unfolded(&rig, task).await;
	upload_copy(&rig, layer, id, &every_kind(&rig), true).await;
	assert!(rig.rows(layer).await.layer.fold_pending);

	drain(&rig).await;

	assert_eq!(current_files(&rig).await, eligible(&rig));
	assert!(!rig.rows(layer).await.layer.fold_pending);
	for id in waiting {
		assert!(
			rig.rows(id).await.layer.fold_pending,
			"a waiting Fold is left alone"
		);
	}
}

/// A rebase whose tree is not ready asks for it once and stays pinned with a
/// notice at every Stint, through a full Tenant too; it goes ahead once the
/// tree is built.
#[rstest::rstest]
#[tokio::test]
async fn a_rebase_stays_pinned_until_its_tree_is_ready(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, copy) = stowed(&rig, &every_kind(&rig), true).await;
	let before = rig.rows(layer).await.layer;
	let mut next = seeded(&rig);
	next.insert("shared/new.txt".into(), sha(b"other"));
	advance(&rig, next.clone(), &[b"other"]).await;
	let pinned = async || {
		assert_eq!(start_stint(&rig.store, task).await, [PodNotice::TreePin]);
		assert_eq!(
			rig.rows(layer).await.layer.base_version_id,
			before.base_version_id
		);
	};

	for _ in 0..2 {
		pinned().await;
		assert!(matches!(tree(&rig, copy).await, read::TreeStatus::Pending));
		assert_eq!(materialize_commands(&rig).await.len(), 1);
	}

	set_retained_limit(&rig, Some(1)).await;
	drain(&rig).await;
	pinned().await;
	assert!(matches!(
		tree(&rig, copy).await,
		read::TreeStatus::QuotaBlocked
	));
	assert!(
		materialize_commands(&rig).await.is_empty(),
		"a paused tree is not asked for again"
	);

	set_retained_limit(&rig, None).await;
	crate::database::test_root(async |outside| maintain(outside, &rig.store, FAST).await)
		.await
		.unwrap();
	drain(&rig).await;
	assert_eq!(start_stint(&rig.store, task).await, Vec::<PodNotice>::new());
	let rebased = rig.rows(layer).await.layer;
	assert_eq!(files_of(&rig, rebased.base_version_id).await, next);
}

/// A rebase whose tree will never be built stays pinned, says why at every
/// Stint, and never asks for the same tree again.
#[rstest::rstest]
#[tokio::test]
async fn a_rebase_without_a_tree_stays_pinned_and_does_not_ask_again(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (task, layer, copy) = stowed(&rig, &every_kind(&rig), false).await;
	let before = rig.rows(layer).await.layer;
	let mut next = seeded(&rig);
	next.insert("shared/new.txt".into(), sha(b"other"));
	advance(&rig, next, &[b"other"]).await;
	assert_eq!(start_stint(&rig.store, task).await, [PodNotice::TreePin]);
	drain(&rig).await;
	let failed = checkpoint(&rig, layer, copy).await;
	assert_eq!(
		failed.materialization_state,
		MaterializationState::Failed.as_str()
	);

	for _ in 0..2 {
		let notices = start_stint(&rig.store, task).await;
		let [notice] = notices.as_slice() else {
			panic!("expected one notice, got {notices:?}");
		};
		assert!(
			matches!(
				notice,
				PodNotice::CheckpointUnreadable { error }
					if error.starts_with("legacy_unreconstructable")
			),
			"{notice:?}"
		);
		assert!(materialize_commands(&rig).await.is_empty());
	}
	assert_eq!(checkpoint(&rig, layer, copy).await, failed);
	let after = rig.rows(layer).await.layer;
	assert_eq!(after.base_version_id, before.base_version_id);
	assert_eq!(after.restore, before.restore);
	assert_eq!(failed.state, CheckpointState::Saved.as_str());
}

/// What `task`'s stored files are read from, as a judge asks.
async fn saved_tree(rig: &Rig, task: Uuid) -> std::result::Result<view::SavedTree, view::Unserved> {
	let layer = layer_row(rig, task).await.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let tree = view::saved_tree(&mut tx, &layer).await.unwrap();
	tx.commit().await.unwrap();
	tree
}

/// A judge reads the files of a Stowed Task from its copy once their tree is
/// built, and asks for that tree itself.
#[rstest::rstest]
#[tokio::test]
async fn a_stowed_task_is_judged_on_its_copy(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let bytes = every_kind(&rig);
	let (task, _, _) = stowed(&rig, &bytes, true).await;

	let Err(view::Unserved::Pending(Some(request))) = saved_tree(&rig, task).await else {
		panic!("the tree is not built yet");
	};
	crate::database::test_root(async |outside| request.ask(outside, &rig.store).await)
		.await
		.unwrap();
	drain(&rig).await;

	let tree = saved_tree(&rig, task).await.unwrap();
	let mut asked: std::collections::BTreeSet<_> = visible(&rig).into_keys().collect();
	asked.extend(["gone", "sym", "pipe"].map(|name| format!("{}/{name}", home(&rig))));
	assert_eq!(
		tree.digests(&rig.store, &asked).await.unwrap(),
		Some(visible(&rig))
	);
}

/// Only the newest copy counts: one being taken holds the read back, and an
/// older one that is still retried does not.
#[rstest::rstest]
#[tokio::test]
async fn an_older_retry_does_not_hide_a_newer_copy(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	seed(&rig).await;
	let bytes = every_kind(&rig);
	let (task, layer, _) = placed_layer(&rig).await;
	let now = lifecycle::clock(Utc::now());
	let older = Uuid::new_v4();
	rig.step(layer, Event::CopyNeeded { id: older }, now).await;
	assert!(matches!(
		saved_tree(&rig, task).await,
		Err(view::Unserved::Pending(None))
	));
	let failed = Event::SaveFailed {
		task_generation: rig.slot(layer).await.layer.task_generation,
		checkpoint: CheckpointKey::Copy(older),
		counted: true,
	};
	rig.step(layer, failed, now).await;

	let newer = save_copy(&rig, layer, &bytes, true).await;
	assert!(matches!(
		saved_tree(&rig, task).await,
		Err(view::Unserved::Pending(Some(_)))
	));
	request(&rig, layer, newer).await;
	drain(&rig).await;
	assert!(saved_tree(&rig, task).await.is_ok());

	rig.step(layer, Event::CopyNeeded { id: Uuid::new_v4() }, now)
		.await;
	assert!(
		matches!(
			saved_tree(&rig, task).await,
			Err(view::Unserved::Pending(None))
		),
		"a newer copy is being taken"
	);
}

/// A Task whose Pod was ensured before `PodStarted` recorded `claim_uid` must
/// stay `fold_pending` instead of settling empty. The Pod still runs until its
/// stop time, and the final copy that the Fold reads is taken then.
#[rstest::rstest]
#[tokio::test]
async fn an_ensured_volume_without_a_claim_waits_for_observation_before_folding(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let dir = home(&rig);
	seed(&rig).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	lifecycle::record_ensured(&mut tx, layer, placed.fence.pod_generation, now)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let (message_id, _) = complete(&rig.store, &rig, task).await;
	let stop_at = now + chrono::Duration::seconds(10);
	rig.step(layer, Event::TaskEnded { stop_at }, now).await;
	rig.step(layer, Event::Tick, now).await;
	test_root(async |outside| events::folds(outside, &rig.store).await)
		.await
		.unwrap();
	assert!(
		rig.rows(layer).await.layer.fold_pending,
		"an ensured live volume must not settle empty before its claim is observed"
	);
	assert_eq!(folded(&rig, task, message_id).await, None);

	rig.step(layer, observed(&placed, started("claim-ensured"), now), now)
		.await;
	let stopping = rig.step(layer, Event::Tick, stop_at).await;
	assert_eq!(stopping.step.slot.layer.state, LayerState::Saving);
	let key = stopping
		.step
		.commands
		.iter()
		.find_map(|command| match command {
			Command::TakeSnapshot { checkpoint, .. } => Some(*checkpoint),
			_ => None,
		})
		.expect("the final copy is requested at the stop time");
	let generation = stopping.step.slot.layer.task_generation;
	let bytes = every_kind(&rig);
	let digest = store_archive(&rig, &bytes).await;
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
	assert_eq!(saved.step.ignored, None, "the final copy is saved");
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let mut rows = lifecycle::load(&mut tx, layer).await.unwrap().unwrap();
		let capture = lifecycle::Capture::of(&rows.layer, generation);
		lifecycle::record_capture(&mut *tx, &mut rows, key, &capture, bytes.len() as u64)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	test_root(async |outside| events::folds(outside, &rig.store).await)
		.await
		.unwrap();
	drain(&rig).await;
	test_root(async |outside| events::folds(outside, &rig.store).await)
		.await
		.unwrap();

	assert_eq!(
		folded(&rig, task, message_id).await,
		Some(FoldResult::Conflict(format!(
			"{dir}/pipe (unsupported_file_type); {dir}/sym (unsupported_file_type)"
		))),
		"only the special files are left out"
	);
	assert_eq!(current_files(&rig).await, eligible(&rig));
}
