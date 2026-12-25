//! Native Skill contracts adapt to shared application workflows.
use super::{
	contracts::{Area, FileEntry},
	service::{Drawn, Outside as StoredFiles},
};
#[cfg(test)]
use crate::apps::execution::capabilities::serializers::skills::SkillMetadata;
pub use crate::apps::execution::capabilities::serializers::skills::{
	SkillAttachment, SkillList, SkillLoad, SkillRead,
};
use crate::apps::execution::repositories::files::Scope;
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
use aidash_domain::capabilities::skills::{
	PublicSkillMetadata, ReleaseSkillLoad, ReleaseText, SkillCorrection, SkillLoadCall,
	SkillLoadOutcome, SkillReadOutcome, release_skill_id,
};
use aidash_domain::tool::KnowledgeRefusal;
use serde_json::Value;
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

pub(crate) async fn context(
	outside: &mut OutsideTx,
	store: &Store,
	authority: &WorkerAuthority,
	run: &Run,
) -> Result<String> {
	answered(outside, store, authority, run, |scope, run| {
		Box::pin(application::context(scope, run))
	})
	.await
}
pub(crate) async fn context_items(
	outside: &mut OutsideTx,
	store: &Store,
	authority: &WorkerAuthority,
	run: &Run,
) -> Result<Vec<application::ContextItem>> {
	answered(outside, store, authority, run, |scope, run| {
		Box::pin(application::context_items(scope, run))
	})
	.await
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
#[cfg(test)]
use super::contracts::FileScope;
#[cfg(test)]
use crate::apps::execution::capabilities::serializers::skills::Pinned;
#[cfg(test)]
use serde_json::json;
#[cfg(test)]
fn escaped_instruction_len(text: &str) -> Result<usize> {
	aidash_application::capabilities::skills::escaped_instruction_len(text).map_err(Into::into)
}
#[cfg(test)]
fn pinned_context_reserve(pinned: &[Pinned]) -> Result<usize> {
	aidash_application::capabilities::skills::pinned_context_reserve(
		&pinned.iter().cloned().map(Into::into).collect::<Vec<_>>(),
	)
	.map_err(Into::into)
}
#[cfg(test)]
#[path = "../tests/services_skills_review_tests.rs"]
mod review_tests;

const RELEASE_SKILL_LOAD: &str = "release_skill_load";

fn receipt_id(run: &Run, binding: &aidash_domain::registry::bindings::ResolvedBinding) -> Uuid {
	Uuid::new_v5(&run.id, release_skill_id(&binding.identity).as_bytes())
}

/// Read the load receipt under the Run's current catalog authority.
pub(crate) async fn release_loaded(
	access: &mut Access,
	run: &Run,
	binding: &aidash_domain::registry::bindings::ResolvedBinding,
) -> Result<bool> {
	match super::records::get(access, receipt_id(run, binding), RELEASE_SKILL_LOAD).await {
		Ok(record) if record.data["digest"] == binding.digest => {
			crate::authorization::catalog::entry(access, &binding.identity.local(), "skill.use")
				.await?;
			Ok(true)
		}
		Ok(_) => Err(crate::Error::Conflict("SKILL_CONTENT_CHANGED".into())),
		Err(crate::Error::NotFound(_)) => Ok(false),
		Err(error) => Err(error),
	}
}

/// Legacy Skill readers expose release Skills without mounting their packages
/// or requiring a Runner or Working Area. Existing mounted Skills share the list.
pub(crate) async fn release_tool(
	store: &Store,
	access: &mut Access,
	run: &Run,
	name: &str,
	input: Value,
) -> Result<Option<Value>> {
	use aidash_application::capabilities::{
		files::admit_tool,
		skills::{list_page, text_chunk},
	};
	use aidash_application::ports::capabilities::skills::SkillScope;
	use aidash_domain::registry::rules::{
		is_release_skill, skill_body, skill_files, validate_path,
	};
	use serde_json::json;

	if name == "skill_read" && input.get("skill").is_some() {
		return Ok(None);
	}
	let Some(snapshot) = run.context.binding_snapshot.as_ref() else {
		return Ok(None);
	};
	let release = snapshot
		.bindings
		.iter()
		.filter(|binding| {
			binding.excluded_reason.is_none() && is_release_skill(&binding.definition)
		})
		.collect::<Vec<_>>();
	if release.is_empty() {
		return Ok(None);
	}
	let metadata = |binding: &aidash_domain::registry::bindings::ResolvedBinding| {
		let entry = &binding.definition;
		PublicSkillMetadata {
			skill_id: release_skill_id(&binding.identity),
			name: entry
				.name
				.get("en")
				.cloned()
				.unwrap_or_else(|| entry.id.clone()),
			description: entry.description.get("en").cloned().unwrap_or_default(),
			origin: binding.identity.resource_id(),

			license: entry.config["license"].as_str().map(str::to_owned),
		}
	};
	let find_release = |id: Uuid| {
		release
			.iter()
			.copied()
			.find(|binding| release_skill_id(&binding.identity) == id)
	};
	let selected = match name {
		"skill_load" => {
			let request: SkillLoadCall = serde_json::from_value(input.clone())?;
			let Some(binding) = find_release(request.skill_id) else {
				return Ok(None);
			};
			Some(binding)
		}
		"skill_read" => {
			let request: SkillRead = serde_json::from_value(input.clone())?;
			let Some(binding) = find_release(request.skill_id) else {
				return Ok(None);
			};
			Some(binding)
		}
		_ => None,
	};
	let metadata_run = run.metadata();
	let input = admit_tool(
		&mut crate::bootstrap::file_scope(Some(store), access, Some(run)),
		&metadata_run,
		name,
		input,
	)
	.await?;
	if let Some(binding) = selected {
		if name == "skill_read" {
			let request: SkillRead = serde_json::from_value(input)?;
			if release_skill_id(&binding.identity) != request.skill_id
				|| request
					.digest
					.is_some_and(|digest| digest != binding.digest)
			{
				return Err(crate::Error::ToolRefused(
					KnowledgeRefusal::SkillContentChanged.boxed(),
				));
			}
			crate::authorization::catalog::entry(access, &binding.identity.local(), "skill.use")
				.await?;
			validate_path(&request.path)?;
			let file = skill_files(&binding.definition)?
				.into_iter()
				.find(|file| file.path == request.path);
			let (text, encoding) = match file {
				Some(file) => (file.content, file.encoding),
				None if request.path == "SKILL.md" => {
					(skill_body(&binding.definition)?.to_owned(), None)
				}
				None => {
					return Err(crate::Error::ToolRefused(
						KnowledgeRefusal::SkillFileUnavailable.boxed(),
					));
				}
			};
			if encoding.as_deref() == Some("base64") {
				return Ok(Some(json!(SkillReadOutcome::ReleaseBinary {
					skill: metadata(binding),
					path: request.path,
					encoding: "binary".into(),
					truncated: false
				})));
			}
			let maximum = crate::apps::execution::repositories::files::run_read_bytes(Some(run));
			let limit = request.max_chars.unwrap_or(maximum);
			let requested = request.offset.unwrap_or(0);
			let total = text.chars().count();
			let offset = requested.min(total);
			let (content, next) = text_chunk(&text, offset, limit, maximum)?;
			return Ok(Some(json!(SkillReadOutcome::Text {
				skill: metadata(binding),
				path: request.path,
				content: content.into(),
				next_offset: next,
				truncated: next.is_some(),
				files: (),
				release: Some(ReleaseText {
					text: content.into(),
					encoding: encoding.unwrap_or_else(|| "utf8".into()),
					offset,
					total_chars: total
				}),
				input_correction: SkillCorrection::clamped("offset", requested, offset)
			})));
		}
		let request: SkillLoadCall = serde_json::from_value(input)?;
		if release_skill_id(&binding.identity) != request.skill_id
			|| request
				.expected_digest
				.is_some_and(|digest| digest != binding.digest)
		{
			return Err(crate::Error::ToolRefused(
				KnowledgeRefusal::SkillContentChanged.boxed(),
			));
		}
		crate::authorization::catalog::entry(access, &binding.identity.local(), "skill.use")
			.await?;
		// Serialize a first load and its retry on the existing Run record.
		crate::apps::execution::models::RunInput::locked_run(access.tx.native_mut(), run.id)
			.await?;
		if !release_loaded(access, run, binding).await? {
			super::records::insert(
				access,
				receipt_id(run, binding),
				None,
				RELEASE_SKILL_LOAD,
				"loaded",
				json!({"run_id":run.id, "digest":binding.digest}),
				None,
			)
			.await?;
		}
		let files = skill_files(&binding.definition)?
			.into_iter()
			.map(|file| file.path)
			.collect::<Vec<_>>();
		return Ok(Some(json!(SkillLoadOutcome::Release(ReleaseSkillLoad {
			skill: metadata(binding),
			files,
			loaded: true
		}))));
	}
	let mut listed = Vec::new();
	let settings = AgentConfig::from_snapshot(snapshot)?;
	if settings.core_capabilities.skills {
		let mut scope = crate::bootstrap::file_scope(Some(store), access, Some(run));
		scope.context_authority(&metadata_run).await?;
		let record = scope.skill_record(run.id).await?;
		let mounted: Vec<aidash_domain::capabilities::skills::Pinned> =
			serde_json::from_value(record.data)?;
		listed.extend(
			mounted
				.iter()
				.map(|skill| PublicSkillMetadata::from(&skill.metadata)),
		);
	}
	listed.extend(release.into_iter().map(metadata));
	Ok(Some(json!(list_page(&listed, input)?)))
}
