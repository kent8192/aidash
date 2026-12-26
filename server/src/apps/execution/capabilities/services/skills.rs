//! Native Skill contracts adapt to shared application workflows.
use super::contracts::{Area, FileEntry};
pub use crate::apps::execution::capabilities::serializers::skills::SkillAttachment;
use crate::apps::execution::repositories::files::Scope;
use crate::{
	Result, authorization::access::Access, domain::Run, registry::AgentConfig, store::Store,
};
use aidash_application::capabilities::{
	files::stored::{Attempt, StoredAnswer},
	skills as application,
};
use std::collections::BTreeMap;
use uuid::Uuid;
pub(crate) fn imported(value: crate::skill_import::ImportedSkill) -> Result<SkillAttachment> {
	aidash_domain::capabilities::skills::imported(value.source, value.instructions, value.files)
		.map_err(Into::into)
}
pub(crate) async fn pin(
	store: &Store,
	access: &mut Access,
	run: Uuid,
	area: &Area,
	config: &AgentConfig,
) -> Result<()> {
	aidash_application::capabilities::skills::pin(
		&mut crate::bootstrap::file_scope(Some(store), access, None),
		run,
		&area.into(),
		config,
	)
	.await
	.map_err(Into::into)
}
/// A Skill call on one scope. It is boxed because the compiler cannot prove an
/// async closure that borrows its arguments and its captures `Send`.
type Answer<'s, T> = futures_util::future::BoxFuture<'s, aidash_application::Result<Attempt<T>>>;

/// Answer a Skill call that runs while a step's authority lease is open. What
/// it asks to read is read under that lease, because the step's later calls
/// rely on what the lease has checked. It ends when no step keeps a
/// transaction open between its calls (ADR 0234, #2015).
async fn under_step_lease<T>(
	store: &Store,
	access: &mut Access,
	run: &Run,
	call: impl for<'s, 'a> Fn(&'s mut Scope<'a>, &'s aidash_domain::RunMetadata) -> Answer<'s, T>
	+ Send
	+ Sync,
) -> Result<T> {
	let metadata = run.metadata();
	let mut stored = None;
	for _ in 0..2 {
		let mut scope = crate::bootstrap::file_scope(Some(store), access, Some(run));
		scope.stored = stored.take();
		let query = match call(&mut scope, &metadata).await? {
			Attempt::Done(value) => return Ok(value),
			Attempt::Read(query) => query,
		};
		let mut files = BTreeMap::new();
		for file in query.files() {
			let bytes = store
				.capabilities
				.read(access, &FileEntry::from(file.clone()))
				.await?;
			files.insert(file.file_id, bytes);
		}
		stored = Some((query.key(), StoredAnswer::Files(files)));
	}
	Err(crate::Error::Conflict("FILE_CHANGED".into()))
}

pub(crate) async fn direct(
	store: &Store,
	access: &mut Access,
	run: &Run,
) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
	under_step_lease(store, access, run, |scope, run| {
		Box::pin(application::direct(scope, run))
	})
	.await
}
pub(crate) async fn direct_body(
	store: &Store,
	access: &mut Access,
	run: &Run,
	skill_id: Uuid,
	digest: &str,
) -> Result<Option<String>> {
	let digest = digest.to_owned();
	under_step_lease(store, access, run, move |scope, run| {
		let digest = digest.clone();
		Box::pin(async move { application::direct_body(scope, run, skill_id, &digest).await })
	})
	.await
}
pub(crate) async fn direct_file(
	store: &Store,
	access: &mut Access,
	run: &Run,
	skill_id: Uuid,
	digest: &str,
	path: &str,
) -> Result<Option<Vec<u8>>> {
	let (digest, path) = (digest.to_owned(), path.to_owned());
	under_step_lease(store, access, run, move |scope, run| {
		let (digest, path) = (digest.clone(), path.clone());
		Box::pin(
			async move { application::direct_file(scope, run, skill_id, &digest, &path).await },
		)
	})
	.await
}
pub(crate) async fn mounted(access: &mut Access, run: Uuid) -> Result<Vec<FileEntry>> {
	aidash_application::capabilities::skills::mounted(
		&mut crate::bootstrap::file_scope(None, access, None),
		run,
	)
	.await
	.map(|files| files.into_iter().map(Into::into).collect())
	.map_err(Into::into)
}
