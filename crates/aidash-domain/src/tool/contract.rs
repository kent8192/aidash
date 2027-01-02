//! The provider determines what a tool does. Bindings can only narrow its use.
use super::{BuiltinTool, Concurrency};
use crate::{
	Error, Result,
	agent_plugin::{ListedTool, PinnedServer, schema_digest},
	capabilities::{
		CoreCapabilities,
		files::{FileRead, Representation, ScratchRead},
	},
	consent::CallEffect,
	media::{FileSelection, ModelMedia, PageImageSelection, ScratchImageSelection},
	registry::bindings::QualifiedRef,
	task::RunKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Whether the same call may be repeated safely, and who can settle an outcome Aidash does
/// not know (ADR 0258). A contract cannot say the first without the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ToolEffect {
	/// Addressed user resources remain unchanged; audit receipts are allowed. There is no
	/// outcome to settle.
	ReadOnly,
	/// Repeating the same invocation key does not duplicate its effect.
	Idempotent(Settles),
	/// No replay guarantee; severity and approval are separate declarations.
	Unsafe(Settles),
}

/// Who settles an unknown outcome. Aidash's own record of the invocation is always asked
/// first; this names who is asked when it does not answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Settles {
	/// Aidash's own record of the operation holds the answer.
	Record,
	/// The Agent can see what happened by reading with this tool, when the Run has it, and a
	/// receipt otherwise.
	Reading(BuiltinTool),
	/// Only a verifiable receipt for this dispatch can settle the outcome.
	Receipt,
}

impl ToolEffect {
	/// Who settles an unknown outcome. A read has none to settle.
	pub fn settles(self) -> Option<Settles> {
		match self {
			Self::ReadOnly => None,
			Self::Idempotent(settles) | Self::Unsafe(settles) => Some(settles),
		}
	}

	/// The tool that reads what is in question after an unknown outcome.
	pub fn reading(self) -> Option<BuiltinTool> {
		match self.settles() {
			Some(Settles::Reading(tool)) => Some(tool),
			Some(Settles::Record | Settles::Receipt) | None => None,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Continuation {
	Ordinary,
	Human,
	Wait,
	Operation,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ResultFitting {
	Messages,
	JournalText,
	JournalSearch,
	/// A `skill_asset_read` text page: `content` from `offset` to `next_offset`.
	SkillAsset,
	/// A `capability_describe` result, useful only complete: recorded whole
	/// when it fits the remaining request budget, otherwise deferred.
	CapabilityDescription,
	/// A `capability_search` page, cut to its leading results that fit the
	/// remaining request budget; `next_cursor` resumes after the last kept one.
	CapabilitySearch,
	Observation,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum CorePermission {
	Files,
	Shell,
	Python,
	Patch,
	Skills,
	Outbound,
}
impl CorePermission {
	pub fn permitted(self, config: &CoreCapabilities) -> bool {
		match self {
			Self::Files => config.files,
			Self::Shell => config.shell,
			Self::Python => config.python,
			Self::Patch => config.patch,
			Self::Skills => config.skills,
			Self::Outbound => config.outbound,
		}
	}
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum ToolIdentity {
	Builtin(BuiltinTool),
	Descriptor(QualifiedRef),
	AgentPlugin {
		plugin: String,
		digest: String,
		server: String,
		tool: String,
		schema_digest: String,
	},
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolBehavior {
	pub effect: ToolEffect,
	pub fitting: Option<ResultFitting>,
	pub continuation: Continuation,
	pub yields_model_media: bool,
	pub exposure_update: bool,
	#[serde(skip_serializing_if = "Concurrency::is_sequential")]
	pub concurrency: Concurrency,
}

impl ToolBehavior {
	fn new(effect: ToolEffect) -> Self {
		Self {
			effect,
			fitting: None,
			continuation: Continuation::Ordinary,
			yields_model_media: false,
			exposure_update: false,
			concurrency: Concurrency::Sequential,
		}
	}

	/// Check the scope, source version and rendition before attaching a page to model input.
	pub fn checked_page_image(input: &Value, output: &Value) -> Result<PageImageSelection> {
		let read = FileRead::deserialize(input)?;
		let page: PageImageSelection = serde_json::from_value(output["selection"].clone())?;
		let source = &page.source;
		let requested = read
			.page
			.or_else(|| read.visual.as_ref()?.cell_range.as_ref().map(|_| 1));
		if read.representation != Representation::PageImage
			|| output["status"] != "completed"
			|| source.scope != read.scope
			|| source.file_id != read.file_id
			|| source.version <= 0
			|| read.version.is_some_and(|v| v != source.version)
			|| read
				.expected_digest
				.is_some_and(|d| d != page.source_digest)
			|| page.page == 0
			|| requested != Some(page.page)
			|| read.visual.unwrap_or_default() != page.visual.clone().unwrap_or_default()
			|| (!output["page"].is_null() && output["page"] != page.page)
			|| (!output["image"]["digest"].is_null()
				&& output["image"]["digest"] != page.page_image)
			|| (!output["metadata"]["path"].is_null() && output["metadata"]["path"] != source.path)
			|| (!output["metadata"]["digest"].is_null()
				&& output["metadata"]["digest"] != page.source_digest)
		{
			return Err(Error::Invalid(
				"page image does not match file_read selector".into(),
			));
		}
		Ok(page)
	}

	pub fn model_media_selection(
		&self,
		input: &Value,
		output: &Value,
	) -> Result<Option<ModelMedia>> {
		if !self.yields_model_media || output["status"] != "completed" {
			return Ok(None);
		}
		if input["representation"] == "page_image" {
			if output.get("selection").is_none()
				&& (output["sheets"].is_array() || output["visual_details_verified"] == false)
			{
				return Ok(None);
			}
			return Self::checked_page_image(input, output)
				.map(|page| Some(ModelMedia::PageImage(page)));
		}
		if input["representation"] != "model_input" {
			return Ok(None);
		}
		let invalid = || Error::Invalid("media does not match file_read selector".into());
		if input.get("path").is_some() {
			let read = ScratchRead::deserialize(input)?;
			let image: ScratchImageSelection = serde_json::from_value(output["selection"].clone())?;
			if image.scratch_path != read.path
				|| output["metadata"]["scratch_path"] != read.path
				|| output["metadata"]["digest"] != image.expected_digest
				|| read
					.expected_digest
					.is_some_and(|d| d != image.expected_digest)
			{
				return Err(invalid());
			}
			return Ok(Some(ModelMedia::ScratchImage(image)));
		}
		let read = FileRead::deserialize(input)?;
		let file: FileSelection = serde_json::from_value(output["selection"].clone())?;
		if read.scope != file.scope
			|| read.file_id != file.file_id
			|| file.version <= 0
			|| read.version.is_some_and(|v| v != file.version)
			|| read
				.expected_digest
				.is_some_and(|d| d != file.expected_digest)
			|| output["metadata"]["file_id"] != input["file_id"]
			|| output["metadata"]["digest"] != file.expected_digest
		{
			return Err(invalid());
		}
		Ok(Some(ModelMedia::File(file)))
	}
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolContract {
	pub identity: ToolIdentity,
	pub core: Option<CorePermission>,
	pub provider_owned: bool,
	pub behavior: ToolBehavior,
	/// Aliasing and installation preserve the underlying operation.
	pub builtin: Option<BuiltinTool>,
	pub external: bool,
}

impl ToolContract {
	pub fn available_to(&self, kind: RunKind) -> bool {
		self.builtin
			.map_or(kind == RunKind::Participant, |tool| tool.available_to(kind))
	}

	/// An idempotency declaration never permits a second external dispatch (ADR 0286).
	pub fn replay_safe(&self) -> bool {
		match self.behavior.effect {
			ToolEffect::ReadOnly => true,
			ToolEffect::Idempotent(_) => !self.external,
			ToolEffect::Unsafe(_) => false,
		}
	}

	pub fn call_effect(&self, discloses: bool) -> CallEffect {
		match self.behavior.effect {
			_ if discloses => CallEffect::Discloses,
			ToolEffect::ReadOnly => CallEffect::KnownRead,
			ToolEffect::Idempotent(_) => CallEffect::Changes,
			ToolEffect::Unsafe(_) => CallEffect::Uncertain,
		}
	}

	pub fn digest(&self) -> Result<String> {
		Ok(crate::registry::digest(&serde_json::to_value(self)?))
	}

	pub fn pinned(self, digest: &str) -> Result<Option<Self>> {
		Ok((self.digest()? == digest).then_some(self))
	}

	pub(super) fn outside(identity: ToolIdentity, effect: ToolEffect) -> Self {
		Self {
			identity,
			core: None,
			provider_owned: false,
			behavior: ToolBehavior::new(effect),
			builtin: None,
			external: true,
		}
	}

	/// Check the Workspace's declaration for this Plugin, server, tool and live schema.
	pub fn agent_plugin(server: &PinnedServer, listed: &ListedTool) -> Result<Self> {
		let pin = server
			.tools
			.iter()
			.find(|p| p.name == listed.name)
			.ok_or(super::AdmissionRefusal::PluginTool)?;
		let digest = schema_digest(&listed.input_schema);
		let effect = if pin.read_only
			&& pin.schema_digest == digest
			&& pin.input_schema == listed.input_schema
		{
			ToolEffect::ReadOnly
		} else {
			ToolEffect::Unsafe(Settles::Receipt)
		};
		Ok(Self::outside(
			ToolIdentity::AgentPlugin {
				plugin: server.plugin.to_string(),
				digest: server.digest.clone(),
				server: server.server.to_string(),
				tool: listed.name.clone(),
				schema_digest: digest,
			},
			effect,
		))
	}
}
pub fn builtin_contract(name: &str) -> Option<ToolContract> {
	use BuiltinTool::*;
	let tool = BuiltinTool::parse(name)?;
	let core = match tool {
		FileRead | FileSearch | FileImport | FileSave | FileRemove | FileCopy | DocumentRead
		| DocumentCreate | DocumentPoll | DocumentCancel => Some(CorePermission::Files),
		Shell | ShellPoll | ShellCancel | ProcessList | ProcessLog | ProcessStop
		| LivePreviewStart | LivePreviewStop => Some(CorePermission::Shell),
		CodeInterpreter | PythonPoll | PythonCancel => Some(CorePermission::Python),
		ApplyPatch => Some(CorePermission::Patch),
		SkillAssetRead => Some(CorePermission::Skills),
		OutboundGet => Some(CorePermission::Outbound),
		_ => None,
	};
	let mut behavior = ToolBehavior::new(tool.effect());
	behavior.continuation = match tool {
		HumanRequest | ConnectionRequest | BrowserHandover => Continuation::Human,
		TaskWait | PeerWait => Continuation::Wait,
		Shell | CodeInterpreter | DocumentRead | DocumentCreate => Continuation::Operation,
		_ => Continuation::Ordinary,
	};
	behavior.fitting = match tool {
		MessageRead | MessageSearch => Some(ResultFitting::Messages),
		CapabilityDescribe => Some(ResultFitting::CapabilityDescription),
		CapabilitySearch => Some(ResultFitting::CapabilitySearch),
		SkillAssetRead => Some(ResultFitting::SkillAsset),
		JournalRead => Some(ResultFitting::JournalText),
		JournalSearch | JournalQuery => Some(ResultFitting::JournalSearch),
		_ => None,
	};
	if matches!(tool, FileRead | FileSearch | MemoryLookup) {
		behavior.concurrency = Concurrency::SharedRead;
	}
	behavior.yields_model_media = tool == FileRead;
	behavior.exposure_update = tool == CapabilityLoad;
	let external = matches!(tool, OutboundGet | ResearchFetch | WebRequest | McpStdio)
		|| crate::browser::FORWARDED_TOOLS.contains(&name);
	Some(ToolContract {
		identity: ToolIdentity::Builtin(tool),
		core,
		provider_owned: false,
		behavior,
		builtin: Some(tool),
		external,
	})
}
