//! Run-pinned discovery, complete prompt budgeting and explicit instruction loading.
use crate::{
	Error, Result,
	capabilities::files::stored::{self, Attempt},
	ports::capabilities::skills::{SkillHeadroom, SkillScope},
};
use aidash_domain::tool::KnowledgeRefusal;
use aidash_domain::{
	RunMetadata,
	capabilities::{
		SkillAttachment,
		faults::PodFault,
		operations::{FileScope, MountedFile as FileEntry},
		sessions::Area,
		skills::{
			Pinned, PinnedSkillLoad, PublicSkillFileEntry, PublicSkillFileMetadata,
			PublicSkillMetadata, SkillCorrection, SkillFileProvenance, SkillList, SkillListOutcome,
			SkillLoadCall, SkillLoadOutcome, SkillMetadata, SkillRead, SkillReadOutcome,
			content_digest, validate,
		},
	},
	exposure::{DirectSkill, SkillOriginKind},
	registry::{AgentConfig, SkillFile, bindings::SKILL_ASSET_READ},
};
use base64::Engine;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use uuid::Uuid;
/// The instruction body of a direct Skill, distinct from its packaged assets.
const SKILL_BODY: &str = "SKILL.md";
pub fn escaped_instruction_len(text: &str) -> Result<usize> {
	Ok(serde_json::to_string(text)?.len().saturating_sub(2))
}
pub fn pinned_context_reserve(pinned: &[Pinned]) -> Result<usize> {
	let mut reserve =
		escaped_instruction_len("\nPinned Skills (select by UUID and origin; use skill_load):\n")?;
	for skill in pinned {
		reserve = reserve
			.saturating_add(escaped_instruction_len(&serde_json::to_string(
				&skill.metadata,
			)?)?)
			.saturating_add(escaped_instruction_len("\n")?);
		if skill.loaded {
			let file = skill
				.files
				.iter()
				.find(|file| file.path == "SKILL.md")
				.ok_or_else(|| Error::Internal("pinned Skill holds no SKILL.md".into()))?;
			// Older pinned records lack the exact length. Six escaped JSON bytes
			// per source byte safely bounds all valid UTF-8 instruction text.
			let instruction_len = skill.instruction_json_len.unwrap_or_else(|| {
				usize::try_from(file.size)
					.unwrap_or(usize::MAX)
					.saturating_mul(6)
			});
			reserve = reserve
				.saturating_add(instruction_len)
				.saturating_add(escaped_instruction_len("\n")?);
		}
	}
	Ok(reserve)
}
pub async fn pin(
	scope: &mut dyn SkillScope,
	run: Uuid,
	area: &Area,
	config: &AgentConfig,
) -> Result<()> {
	if !config.core_capabilities.skills {
		return Ok(());
	}
	let mut attachments = config.skill_attachments.clone();
	let manifest = serde_json::from_value::<Vec<FileEntry>>(area.manifest.clone())?;
	for root in &config.skill_roots {
		for entry in &manifest {
			let Some(relative) = entry.path.strip_prefix(&format!("{root}/")) else {
				continue;
			};
			let Some((name, "SKILL.md")) = relative.split_once('/') else {
				continue;
			};
			if name.is_empty() {
				continue;
			}
			let prefix = format!("{root}/{name}/");
			let mut files = vec![];
			for file in manifest.iter().filter(|f| f.path.starts_with(&prefix)) {
				let bytes = scope.read_skill_file(file).await?;
				let (text, encoding) = match String::from_utf8(bytes) {
					Ok(text) => (text, None),
					Err(error) => (
						base64::engine::general_purpose::STANDARD.encode(error.as_bytes()),
						Some("base64".into()),
					),
				};
				files.push(SkillFile {
					path: file.path[prefix.len()..].into(),
					content: text,
					encoding,
				});
			}
			let at = files
				.iter()
				.position(|f| f.path == "SKILL.md")
				.ok_or_else(|| Error::Internal("Skill package holds no SKILL.md".into()))?;
			let instructions = files.remove(at);
			if instructions.encoding.is_some() {
				return Err(Error::Invalid("SKILL_INSTRUCTIONS_REQUIRE_UTF8".into()));
			}
			let instructions = instructions.content;
			files.sort_by(|a, b| a.path.cmp(&b.path));
			let mut a = SkillAttachment {
				skill_id: Uuid::new_v4(),
				origin: format!("area:{}:{root}/{name}", area.id),
				digest: String::new(),
				instructions,
				files,
			};
			a.digest = content_digest(&a);
			validate(&a)?;
			attachments.push(a);
		}
	}
	let mut pinned = vec![];
	for a in attachments {
		let metadata = validate(&a)?;
		let mut files = vec![];
		let mut instruction_json_len = None;
		let inputs = std::iter::once(SkillFile {
			path: "SKILL.md".into(),
			content: a.instructions,
			encoding: None,
		})
		.chain(a.files);
		for file in inputs {
			use base64::Engine;
			let binary = file.encoding.as_deref() == Some("base64");
			let bytes = if binary {
				base64::engine::general_purpose::STANDARD
					.decode(&file.content)
					.map_err(|_| Error::Invalid("INVALID_SKILL_ENCODING".into()))?
			} else {
				file.content.into_bytes()
			};
			if file.path == "SKILL.md" {
				instruction_json_len = Some(escaped_instruction_len(
					std::str::from_utf8(&bytes)
						.map_err(|_| Error::Internal("SKILL.md is not UTF-8".into()))?,
				)?);
			}
			let (id, digest) = scope.put_skill(area.id, &bytes).await?;
			let mut provenance = json!({"kind":"skill","skill_id":a.skill_id,"origin":a.origin});
			// A declared base64 file stays binary whatever its decoded bytes are.
			if binary {
				provenance["encoding"] = json!("base64");
			}
			files.push(FileEntry {
				file_id: id,
				path: file.path,
				digest,
				size: bytes.len() as u64,
				media_type: "application/octet-stream".into(),
				scope: FileScope::References,
				provenance,
			});
		}
		pinned.push(Pinned {
			metadata,
			files,
			loaded: false,
			instruction_json_len,
		});
	}
	scope.insert_skills(run, area.id, json!(pinned)).await?;
	Ok(())
}
/// The resident name of a release Skill before the Agent loads its body.
pub fn release_summary(entry: &aidash_domain::registry::Entry) -> String {
	format!(
		"{} — use skill_list and skill_load to read the instructions.",
		entry
			.name
			.get("en")
			.map(String::as_str)
			.unwrap_or(&entry.id),
	)
}

pub fn list_page(skills: &[PublicSkillMetadata], input: Value) -> Result<SkillListOutcome> {
	let request: SkillList =
		serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
	let requested = request.limit.unwrap_or(16);
	let start = request.cursor.unwrap_or(0);
	let limit = requested.min(16);
	if start > skills.len() || limit == 0 {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::SkillPageInvalid.boxed(),
		));
	}
	let end = (start + limit).min(skills.len());
	Ok(SkillListOutcome {
		skills: skills[start..end].to_vec(),
		next_cursor: (end < skills.len()).then_some(end),
		truncated: end < skills.len(),
		input_correction: SkillCorrection::clamped("limit", requested, limit),
	})
}

pub async fn invoke(
	scope: &mut dyn SkillScope,
	run: &RunMetadata,
	name: &str,
	input: Value,
) -> Result<Attempt<Value>> {
	let record = scope.skill_record(run.id).await;
	if name == "skill_list" {
		let pinned: Vec<Pinned> = match record {
			Ok(record) => serde_json::from_value(record.data)?,
			// Registry Skills contribute to instructions without a mounted Skill record.
			Err(error @ Error::NotFound(_)) => {
				let config = AgentConfig::from_snapshot(scope.binding_snapshot()?)?;
				if config.core_capabilities.skills {
					return Err(error);
				}
				Vec::new()
			}
			Err(error) => return Err(error),
		};
		let skills: Vec<_> = pinned
			.iter()
			.map(|skill| PublicSkillMetadata::from(&skill.metadata))
			.collect();
		return Ok(json!(list_page(&skills, input)?).into());
	}
	let mut record = record?;
	let mut pinned: Vec<Pinned> = serde_json::from_value(record.data.clone())?;
	let (id, digest, path, offset, limit) = if name == "skill_load" {
		let p: SkillLoadCall =
			serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
		(
			p.skill_id,
			p.expected_digest,
			"SKILL.md".to_owned(),
			0,
			65536,
		)
	} else {
		let p: SkillRead =
			serde_json::from_value(input).map_err(|e| Error::Invalid(e.to_string()))?;
		(
			p.skill_id,
			p.digest,
			p.path,
			p.offset.unwrap_or(0),
			p.max_chars.unwrap_or(scope.limits()?.read_bytes),
		)
	};
	let skill = pinned
		.iter_mut()
		.find(|p| p.metadata.skill_id == id)
		.ok_or_else(|| Error::NotFound("skill unavailable".into()))?;
	if digest.is_some_and(|digest| digest != skill.metadata.digest) {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::SkillContentChanged.boxed(),
		));
	}
	aidash_domain::registry::rules::validate_path(&path)?;
	let file = skill
		.files
		.iter()
		.find(|f| f.path == path)
		.ok_or_else(|| Error::NotFound("skill file unavailable".into()))?;
	let bytes = match one(scope, file)? {
		Attempt::Done(bytes) => bytes,
		Attempt::Read(query) => return Ok(Attempt::Read(query)),
	};
	let Ok(text) = std::str::from_utf8(&bytes) else {
		return Ok(json!(SkillReadOutcome::PinnedBinary {
			skill: (&skill.metadata).into(),
			encoding: "binary".into(),
			truncated: false,
			metadata: PublicSkillFileMetadata {
				file_id: file.file_id,
				path: file.path.clone(),
				size: file.size,
				media_type: file.media_type.clone(),
				scope: file.scope,
				provenance: SkillFileProvenance {
					kind: "skill".into(),
					skill_id: id,
					origin: skill.metadata.origin.clone(),
					encoding: file.provenance["encoding"].as_str().map(str::to_owned)
				}
			}
		})
		.into());
	};
	let maximum = if name == "skill_load" {
		65536
	} else {
		scope.limits()?.read_bytes
	};
	// A clear-intent offset past the end is clamped like a file read, not refused.
	let requested = offset;
	let offset = offset.min(text.chars().count());
	let (content, next) = text_chunk(text, offset, limit, maximum)?;
	let metadata = PublicSkillMetadata::from(&skill.metadata);
	if name != "skill_load" {
		return Ok(json!(SkillReadOutcome::Text {
			skill: metadata,
			path,
			content: content.into(),
			next_offset: next,
			truncated: next.is_some(),
			files: (),
			release: None,
			input_correction: SkillCorrection::clamped("offset", requested, offset)
		})
		.into());
	}
	let result = SkillLoadOutcome::Pinned(PinnedSkillLoad {
		skill: metadata,
		path,
		content: content.into(),
		next_offset: next,
		truncated: next.is_some(),
		files: skill.files.iter().map(PublicSkillFileEntry::from).collect(),
	});
	// Under `deferred@1` all load state lives in the Run's Exposure set.
	if !deferred(scope)? {
		skill.loaded = true;
		record.data = json!(pinned);
		scope.update_skills(&mut record).await?;
	}
	Ok(json!(result).into())
}

/// Scalar-value cursors are independent of the encoded-byte resource cap.
pub fn text_chunk(
	text: &str,
	offset: usize,
	max_chars: usize,
	byte_limit: usize,
) -> Result<(&str, Option<usize>)> {
	let total = text.chars().count();
	if max_chars == 0 || offset > total {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::SkillReadRangeInvalid.boxed(),
		));
	}
	let start = text
		.char_indices()
		.nth(offset)
		.map_or(text.len(), |(index, _)| index);
	let mut end = start;
	let mut count = 0;
	for character in text[start..].chars().take(max_chars) {
		if end - start + character.len_utf8() > byte_limit {
			break;
		}
		end += character.len_utf8();
		count += 1;
	}
	if count == 0 && offset < total {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::SkillReadBudget.boxed(),
		));
	}
	let next = offset + count;
	Ok((&text[start..end], (next < total).then_some(next)))
}
/// One authorized pinned Skill's metadata and currently loaded instructions.
#[derive(Debug, Clone)]
pub struct ContextItem {
	pub metadata: SkillMetadata,
	/// Exact legacy contribution, including its trailing newline(s).
	pub text: String,
}

fn context_sources(
	scope: &dyn SkillScope,
) -> Result<Vec<aidash_domain::registry::bindings::sources::NativeContext>> {
	let Ok(snapshot) = scope.binding_snapshot() else {
		return Ok(vec![]);
	};
	snapshot
		.bindings
		.iter()
		.filter(|binding| {
			binding.excluded_reason.is_none()
				&& binding.definition.kind == "source"
				&& binding.definition.config.get("schema_version").is_some()
		})
		.map(|binding| {
			serde_json::from_value(binding.definition.config.clone()).map_err(Into::into)
		})
		.collect()
}

fn automatic_skill(
	sources: &[aidash_domain::registry::bindings::sources::NativeContext],
	skill: &SkillMetadata,
) -> bool {
	use aidash_domain::context::source::PinPolicy;
	let mut owned = false;
	for source in sources {
		if owns_skill(source, skill) {
			owned = true;
			if source
				.context_source
				.as_ref()
				.is_none_or(|declaration| !matches!(declaration.pin, PinPolicy::OnDemand))
			{
				return true;
			}
		}
	}
	// Registry and plugin Skills keep their existing instruction/discovery rules.
	!owned
}

fn owns_skill(
	source: &aidash_domain::registry::bindings::sources::NativeContext,
	skill: &SkillMetadata,
) -> bool {
	use aidash_domain::registry::bindings::sources::NativeSource;
	match &source.source {
		NativeSource::SkillAttachments { attachments } => attachments
			.iter()
			.any(|attachment| attachment.skill_id == skill.skill_id),
		NativeSource::SkillRoots { roots } => skill
			.origin
			.strip_prefix("area:")
			.and_then(|origin| origin.split_once(':'))
			.is_some_and(|(_, path)| {
				roots
					.iter()
					.any(|root| path.starts_with(&format!("{root}/")))
			}),
		_ => false,
	}
}

fn on_demand_body_asset(
	sources: &[aidash_domain::registry::bindings::sources::NativeContext],
	skill: &SkillMetadata,
	reader: &aidash_domain::registry::bindings::QualifiedRef,
) -> bool {
	sources.iter().any(|source| {
		owns_skill(source, skill)
			&& source.context_source.as_ref().is_some_and(|declaration| {
				matches!(
					declaration.pin,
					aidash_domain::context::source::PinPolicy::OnDemand
				) && declaration.tools.read.contains(reader)
			})
	})
}

pub async fn context(scope: &mut dyn SkillScope, run: &RunMetadata) -> Result<Attempt<String>> {
	let items = match context_items(scope, run).await? {
		Attempt::Done(items) => items,
		Attempt::Read(query) => return Ok(Attempt::Read(query)),
	};
	let mut text = String::from("\nPinned Skills (select by UUID and origin; use skill_load):\n");
	for item in items {
		text.push_str(&item.text);
	}
	Ok(Attempt::Done(text))
}

/// Preserve source identity while using the same authority and reads as `context`.
pub async fn context_items(
	scope: &mut dyn SkillScope,
	run: &RunMetadata,
) -> Result<Attempt<Vec<ContextItem>>> {
	let sources = context_sources(scope)?;
	scope.context_authority(run).await?;
	// Deferred Skill selection still takes a digest (#1856).
	let (support, digests) = if deferred(scope)? {
		(SKILL_ASSET_READ, true)
	} else {
		("skill_list", false)
	};
	let resource = scope.resource(
		"tool",
		&scope
			.binding_snapshot()?
			.operation(support)?
			.identity
			.resource_id(),
		json!({}),
	);
	scope.require(&resource, "tool.invoke").await?;
	let record = scope.skill_record(run.id).await?;
	let pinned: Vec<Pinned> = serde_json::from_value(record.data)?;
	let pinned = pinned
		.into_iter()
		.filter(|skill| automatic_skill(&sources, &skill.metadata))
		.collect::<Vec<_>>();
	let bodies = pinned
		.iter()
		.filter(|skill| skill.loaded)
		.map(|skill| body(skill).cloned())
		.collect::<Result<Vec<_>>>()?;
	let bodies = match stored::whole(scope, bodies)? {
		Attempt::Done(bodies) => bodies,
		Attempt::Read(query) => return Ok(Attempt::Read(query)),
	};
	let mut items = Vec::with_capacity(pinned.len());
	for skill in pinned {
		let mut text = if digests {
			serde_json::to_string(&skill.metadata)?
		} else {
			serde_json::to_string(&json!(PublicSkillMetadata::from(&skill.metadata)))?
		};
		text.push('\n');
		if skill.loaded {
			text.push_str(instructions(&bodies, &skill)?);
			text.push('\n');
		}
		items.push(ContextItem {
			metadata: skill.metadata,
			text,
		});
	}
	Ok(Attempt::Done(items))
}
pub async fn mounted(scope: &mut dyn SkillScope, run: Uuid) -> Result<Vec<FileEntry>> {
	let record = match scope.skill_record(run).await {
		Ok(r) => r,
		Err(Error::NotFound(_)) => return Ok(vec![]),
		Err(e) => return Err(e),
	};
	let pinned: Vec<Pinned> = serde_json::from_value(record.data)?;
	Ok(pinned
		.into_iter()
		.flat_map(|p| {
			p.files.into_iter().map(move |mut f| {
				f.scope = FileScope::References;
				f.path = format!("_skills/{}/{}", p.metadata.skill_id, f.path);
				f
			})
		})
		.collect())
}
pub async fn context_headroom_reserve(scope: &mut dyn SkillHeadroom, run: Uuid) -> Result<usize> {
	let Some(data) = scope.pinned_data(run).await? else {
		return Ok(0);
	};
	pinned_context_reserve(&serde_json::from_value::<Vec<Pinned>>(data)?)
}

/// Runs without an admitted snapshot predate Exposure policies and are legacy.
fn deferred(scope: &dyn SkillScope) -> Result<bool> {
	match scope.binding_snapshot() {
		Ok(snapshot) => Ok(AgentConfig::from_snapshot(snapshot)?
			.exposure_policy()
			.is_deferred()),
		Err(_) => Ok(false),
	}
}

/// The pinned record behind deferred exposure, under the same context
/// authority as `context`, here over the `skill_asset_read` Binding. `None`
/// when Skills are off, the support tool is unbound or nothing is pinned.
async fn exposure_record(
	scope: &mut dyn SkillScope,
	run: &RunMetadata,
) -> Result<Option<(AgentConfig, Vec<Pinned>)>> {
	let snapshot = scope.binding_snapshot()?;
	let config = AgentConfig::from_snapshot(snapshot)?;
	let Some(support) = snapshot
		.operation(SKILL_ASSET_READ)
		.ok()
		.map(|binding| binding.identity.resource_id())
	else {
		return Ok(None);
	};
	if !config.core_capabilities.skills {
		return Ok(None);
	}
	scope.context_authority(run).await?;
	let resource = scope.resource("tool", &support, json!({}));
	scope.require(&resource, "tool.invoke").await?;
	let record = match scope.skill_record(run.id).await {
		Ok(record) => record,
		Err(Error::NotFound(_)) => return Ok(None),
		Err(error) => return Err(error),
	};
	Ok(Some((config, serde_json::from_value(record.data)?)))
}

fn pinned_skill(pinned: Vec<Pinned>, skill_id: Uuid, digest: &str) -> Result<Pinned> {
	let skill = pinned
		.into_iter()
		.find(|skill| skill.metadata.skill_id == skill_id)
		.ok_or_else(|| Error::NotFound("skill unavailable".into()))?;
	// Callers pass catalog digests, so a mismatch is drift, not model input.
	if skill.metadata.digest != digest {
		return Err(Error::Conflict("CAPABILITY_CHANGED".into()));
	}
	Ok(skill)
}

fn body(skill: &Pinned) -> Result<&FileEntry> {
	skill
		.files
		.iter()
		.find(|file| file.path == SKILL_BODY)
		.ok_or_else(|| Error::Internal("pinned Skill holds no SKILL.md".into()))
}

/// The instruction text of `skill` among the `bodies` read for a call.
fn instructions<'a>(bodies: &'a BTreeMap<Uuid, Vec<u8>>, skill: &Pinned) -> Result<&'a str> {
	let bytes = bodies
		.get(&body(skill)?.file_id)
		.ok_or(PodFault::FileChanged)?;
	std::str::from_utf8(bytes).map_err(|_| Error::Internal("SKILL.md is not UTF-8".into()))
}

/// Every byte of one pinned file, or the query that asks for it.
fn one(scope: &mut dyn SkillScope, file: &FileEntry) -> Result<Attempt<Vec<u8>>> {
	Ok(match stored::whole(scope, vec![file.clone()])? {
		Attempt::Done(mut files) => Attempt::Done(
			files
				.remove(&file.file_id)
				.ok_or(PodFault::FileChanged)?,
		),
		Attempt::Read(query) => Attempt::Read(query),
	})
}

/// Pinned direct Skills as Discoverable capabilities of a `deferred@1` Run.
pub async fn direct(
	scope: &mut dyn SkillScope,
	run: &RunMetadata,
) -> Result<Attempt<Vec<DirectSkill>>> {
	let sources = context_sources(scope)?;
	let Some((config, pinned)) = exposure_record(scope, run).await? else {
		return Ok(Attempt::Done(vec![]));
	};
	let reader = scope
		.binding_snapshot()?
		.operation(SKILL_ASSET_READ)?
		.identity
		.clone();
	// A record pinned before its length was kept is measured from its text.
	let unmeasured = pinned
		.iter()
		.filter(|skill| {
			skill.instruction_json_len.is_none() && automatic_skill(&sources, &skill.metadata)
		})
		.map(|skill| body(skill).cloned())
		.collect::<Result<Vec<_>>>()?;
	let unmeasured = match stored::whole(scope, unmeasured)? {
		Attempt::Done(bodies) => bodies,
		Attempt::Read(query) => return Ok(Attempt::Read(query)),
	};
	let mut skills = Vec::with_capacity(pinned.len());
	for skill in pinned {
		let include_body = on_demand_body_asset(&sources, &skill.metadata, &reader);
		let body_bytes = match skill.instruction_json_len {
			Some(length) => length,
			None if !automatic_skill(&sources, &skill.metadata) => skill
				.files
				.iter()
				.find(|file| file.path == SKILL_BODY)
				.map(|file| {
					usize::try_from(file.size)
						.unwrap_or(usize::MAX)
						.saturating_mul(6)
				})
				.unwrap_or(0),
			None => escaped_instruction_len(instructions(&unmeasured, &skill)?)?,
		};
		let origin = if config
			.skill_attachments
			.iter()
			.any(|attachment| attachment.skill_id == skill.metadata.skill_id)
		{
			SkillOriginKind::Attachment
		} else {
			SkillOriginKind::Root
		};
		skills.push(DirectSkill {
			origin,
			body_bytes,
			files: skill
				.files
				.iter()
				.filter(|file| file.path != SKILL_BODY || include_body)
				.map(|file| json!({"path":file.path,"digest":file.digest,"size":file.size}))
				.collect(),
			metadata: skill.metadata,
		});
	}
	Ok(Attempt::Done(skills))
}

/// Resident prompt preparation is automatic context, independently of discovery
/// and manual Skill tools. OnDemand bodies never reach their private reader here.
pub async fn direct_body(
	scope: &mut dyn SkillScope,
	run: &RunMetadata,
	skill_id: Uuid,
	digest: &str,
) -> Result<Attempt<Option<String>>> {
	let sources = context_sources(scope)?;
	let (_, pinned) = exposure_record(scope, run)
		.await?
		.ok_or_else(|| Error::NotFound("skill unavailable".into()))?;
	let skill = pinned_skill(pinned, skill_id, digest)?;
	if !automatic_skill(&sources, &skill.metadata) {
		return Ok(Attempt::Done(None));
	}
	Ok(match one(scope, body(&skill)?)? {
		Attempt::Done(bytes) => Attempt::Done(Some(
			String::from_utf8(bytes)
				.map_err(|_| Error::Internal("SKILL.md is not UTF-8".into()))?,
		)),
		Attempt::Read(query) => Attempt::Read(query),
	})
}

/// Bytes of one packaged file of a pinned direct Skill, `None` for a file
/// declared binary (base64) at pinning. An OnDemand Source may expose SKILL.md
/// through its exact admitted asset reader; automatic resident injection stays off.
pub async fn direct_file(
	scope: &mut dyn SkillScope,
	run: &RunMetadata,
	skill_id: Uuid,
	digest: &str,
	path: &str,
) -> Result<Attempt<Option<Vec<u8>>>> {
	aidash_domain::registry::rules::validate_path(path)?;
	let sources = context_sources(scope)?;
	let (_, pinned) = exposure_record(scope, run)
		.await?
		.ok_or_else(|| Error::NotFound("skill unavailable".into()))?;
	let skill = pinned_skill(pinned, skill_id, digest)?;
	if path == SKILL_BODY
		&& !on_demand_body_asset(
			&sources,
			&skill.metadata,
			&scope
				.binding_snapshot()?
				.operation(SKILL_ASSET_READ)?
				.identity,
		) {
		return Err(Error::ToolRefused(
			KnowledgeRefusal::SkillFileUnavailable.boxed(),
		));
	}
	let file = skill
		.files
		.iter()
		.find(|file| file.path == path)
		.ok_or_else(|| Error::ToolRefused(KnowledgeRefusal::SkillFileUnavailable.boxed()))?;
	if file.provenance["encoding"] == "base64" {
		return Ok(Attempt::Done(None));
	}
	Ok(match one(scope, file)? {
		Attempt::Done(bytes) => Attempt::Done(Some(bytes)),
		Attempt::Read(query) => Attempt::Read(query),
	})
}

/// An Agent's Skill attachment as a Discoverable capability before it is
/// pinned: registration and the Workbench sandbox measure it this way.
pub fn attachment_skill(attachment: &SkillAttachment) -> Result<DirectSkill> {
	use sha2::{Digest, Sha256};
	let metadata = validate(attachment)?;
	let mut files = Vec::with_capacity(attachment.files.len());
	for file in attachment
		.files
		.iter()
		.filter(|file| file.path != SKILL_BODY)
	{
		let bytes = if file.encoding.as_deref() == Some("base64") {
			base64::engine::general_purpose::STANDARD
				.decode(&file.content)
				.map_err(|_| Error::Invalid("INVALID_SKILL_ENCODING".into()))?
		} else {
			file.content.as_bytes().to_vec()
		};
		files.push((file.path.clone(), bytes));
	}
	Ok(DirectSkill {
		metadata,
		origin: SkillOriginKind::Attachment,
		body_bytes: escaped_instruction_len(&attachment.instructions)?,
		files: files
			.iter()
			.map(|(path, bytes)| {
				json!({"path":path,"digest":format!("sha256:{:x}", Sha256::digest(bytes)),"size":bytes.len()})
			})
			.collect(),
	})
}
#[cfg(test)]
mod tests;
