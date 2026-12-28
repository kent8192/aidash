//! Native Skill contracts adapt to shared application workflows.
use super::contracts::{Area, FileEntry};
pub use crate::apps::execution::capabilities::serializers::skills::SkillAttachment;
use crate::apps::execution::repositories::files::Scope;
use crate::capabilities::service::{Drawn, Outside as StoredFiles};
use crate::{
	Result,
	authorization::{access::Access, execution::WorkerAuthority},
	domain::Run,
	registry::AgentConfig,
	store::Store,
};
use aidash_application::{
	OutsideTx,
	capabilities::{files::stored::Attempt, skills as application},
};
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

/// Answer a Skill call of a worker step. What it asks to read is read with no
/// transaction open; the call is then made again in a new phase, which checks
/// the authority and the file records with the bytes at hand (ADR 0234).
async fn answered<T>(
	outside: &mut OutsideTx,
	store: &Store,
	authority: &WorkerAuthority,
	run: &Run,
	call: impl for<'s, 'a> Fn(&'s mut Scope<'a>, &'s aidash_domain::RunMetadata) -> Answer<'s, T>
	+ Send
	+ Sync,
) -> Result<T> {
	let metadata = run.metadata();
	let mut stored = None;
	for _ in 0..2 {
		let mut phase = authority.phase(outside).await?;
		let tenant = phase.identity.tenant.clone();
		let attempt = {
			let mut scope = crate::bootstrap::file_scope(Some(store), &mut phase, Some(run));
			scope.stored = stored.take();
			call(&mut scope, &metadata).await
		};
		let query = match phase.finish(attempt.map_err(Into::into)).await? {
			Attempt::Done(value) => return Ok(value),
			Attempt::Read(query) => query,
		};
		let read = StoredFiles::Stored { tenant, query };
		let drawn = authority
			.outside_transaction(outside, async |outside| read.execute(store, outside).await)
			.await??;
		if let Drawn::Stored(key, answer) = drawn {
			stored = Some((key, answer));
		}
	}
	Err(crate::Error::Conflict("FILE_CHANGED".into()))
}

pub(crate) async fn direct(
	outside: &mut OutsideTx,
	store: &Store,
	authority: &WorkerAuthority,
	run: &Run,
) -> Result<Vec<aidash_domain::exposure::DirectSkill>> {
	answered(outside, store, authority, run, |scope, run| {
		Box::pin(application::direct(scope, run))
	})
	.await
}
pub(crate) async fn direct_body(
	outside: &mut OutsideTx,
	store: &Store,
	authority: &WorkerAuthority,
	run: &Run,
	skill_id: Uuid,
	digest: &str,
) -> Result<Option<String>> {
	let digest = digest.to_owned();
	answered(outside, store, authority, run, move |scope, run| {
		let digest = digest.clone();
		Box::pin(async move { application::direct_body(scope, run, skill_id, &digest).await })
	})
	.await
}
pub(crate) async fn direct_file(
	outside: &mut OutsideTx,
	store: &Store,
	authority: &WorkerAuthority,
	run: &Run,
	skill_id: Uuid,
	digest: &str,
	path: &str,
) -> Result<Option<Vec<u8>>> {
	let (digest, path) = (digest.to_owned(), path.to_owned());
	answered(outside, store, authority, run, move |scope, run| {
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
