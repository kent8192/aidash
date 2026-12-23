use super::CoreCapabilities;
use crate::{
	Error, Result,
	provider::ToolSpec,
	tool::{Tool, ToolContext},
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};
struct CoreTool {
	name: &'static str,
	contract: aidash_domain::tool::ToolContract,
	schema: Value,
	description: std::borrow::Cow<'static, str>,
}
#[async_trait::async_trait]
impl Tool for CoreTool {
	fn agent_result(
		&self,
		receipt: Value,
		replay_safe: bool,
	) -> aidash_domain::agent_result::AgentResult {
		use aidash_domain::tool::outside::{external_agent, outbound};
		if aidash_domain::capabilities::faults::covers(self.name) {
			return aidash_domain::capabilities::faults::result_of(self.name, receipt, replay_safe);
		}
		aidash_domain::tool::ReceiptRefusal::result(&receipt).unwrap_or_else(|| match self.name {
			"outbound_get" => outbound::result(receipt),
			aidash_domain::external_agent::TOOL => external_agent::result(receipt),
			_ => aidash_domain::agent_result::AgentResult::from_untyped(receipt, replay_safe),
		})
	}
	fn contract(&self) -> aidash_domain::tool::ToolContract {
		self.contract.clone()
	}
	fn specification(&self) -> ToolSpec {
		ToolSpec {
			name: self.name.into(),
			parameters: self.schema.clone(),
			description: self.description.to_string(),
		}
	}
	fn replay_safe(&self) -> bool {
		self.contract().replay_safe()
	}
	async fn invoke(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ctx: &ToolContext,
		input: Value,
		key: &str,
	) -> Result<Value> {
		let result = self.call(outside, ctx, input, key).await;
		// Only this family's errors make the round trip; the others stay as they are.
		if !aidash_domain::tool::is_knowledge_tool(self.name) {
			return result;
		}
		aidash_application::tools::knowledge::settle(self.name, result.map_err(Into::into))
			.map_err(Into::into)
	}
}
impl CoreTool {
	async fn call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		ctx: &ToolContext,
		input: Value,
		key: &str,
	) -> Result<Value> {
		if self.name == "skill_read" && input.get("skill").is_some() {
			return crate::tool::builtins()
				.get("skill_read")
				.expect("legacy Skill reader")
				.invoke(outside, ctx, input, key)
				.await;
		}
		if self.name == "mcp_stdio" {
			// The group only carries the Tenant's approval (ADR 0073).
			return Err(
				aidash_domain::tool::outside::OutsideRefusal::StdioGroupNotCallable
					.error()
					.into(),
			);
		}
		let Some(authority) = ctx.home.tool_authority() else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotGranted,
			));
		};
		// The Agent Browser's tools (ADR 0163) run in the Run's Execution Pod through the Run's
		// browser session, under the Run's own authority. They are never remote (Reach::Never).
		if aidash_domain::browser::is_browser_tool(self.name) {
			if !ctx.run.is_local(ctx.store.deployment.as_str()) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::LocalRunOnly,
				));
			}
			return ctx
				.store
				.browser_sessions
				.invoke(
					outside,
					ctx.run.id,
					authority.browser_host(&ctx.store, &ctx.run),
					self.name,
					input,
					key,
				)
				.await
				.map_err(Into::into);
		}
		// A Run executing here for another Home reaches the Home's person and the Home's Run
		// through the Home, not through this Node's own people and Areas (ADR 0139). Neither
		// call holds a transaction across its Federation requests.
		if self.name == "outbound_get" && !ctx.run.is_local(ctx.store.deployment.as_str()) {
			return authority
				.outbound_to_home(&ctx.store, &ctx.run, &ctx.home, input, key)
				.await;
		}
		if crate::apps::drives::tools::handles(self.name, &input) {
			return authority
				.drive_tool(outside, &ctx.store, &ctx.run, self.name, input, key)
				.await;
		}
		if self.name == aidash_domain::external_agent::TOOL {
			return authority
				.external_agent(outside, &ctx.store, &ctx.run, self.name, input, key)
				.await;
		}
		let shared_read = aidash_domain::tool::concurrency::batchable(&self.contract.behavior)
			&& aidash_domain::tool::concurrency::shares_every_resource(self.name, &input);
		authority
			.core_tool(
				outside,
				&ctx.store,
				&ctx.run,
				self.name,
				input,
				key,
				shared_read,
			)
			.await
	}
}
/// The model and HTTP APIs share the exact deserialization types. Inline local
/// OpenAPI references because model providers do not resolve component catalogs.
fn schema<T: schemars::JsonSchema>() -> Value {
	let settings = schemars::generate::SchemaSettings::draft07()
		.with(|settings| settings.inline_subschemas = true);
	serde_json::to_value(settings.into_generator().into_root_schema_for::<T>())
		.expect("serializable input schema")
}

pub(crate) fn add(tools: &mut BTreeMap<String, Arc<dyn Tool>>, config: &CoreCapabilities) {
	tools.extend(
		implementations()
			.into_iter()
			.filter(|(name, _)| config.permits(name)),
	);
}
/// The 1.0.0 declarations of `file_read` and `file_search`, before they read the
/// Scratch Space (#745). Databases seeded with them keep these exact bytes.
pub(crate) fn legacy_specifications() -> BTreeMap<String, ToolSpec> {
	use super::contracts::{FileRead, FileSearch};
	BTreeMap::from([
		(
			"file_search".to_owned(),
			ToolSpec {
				name: "file_search".into(),
				description: "Search authorized files with located provenance and revision-bound continuation. In path mode an empty query lists every path in the scope.".into(),
				parameters: schema::<FileSearch>(),
			},
		),
		(
			"file_read".to_owned(),
			ToolSpec {
				name: "file_read".into(),
				description: "Read authorized text or metadata. Set thread_id and area_id together to read a Subnode you created. Use model_input with an exact digest to include an image or audio file in the next model inference only.".into(),
				parameters: schema::<FileRead>(),
			},
		),
	])
}
/// The immutable file tool schemas published with Execution Pods.
pub(crate) fn pre_scratch_specifications() -> BTreeMap<String, ToolSpec> {
	use super::contracts::{Representation, SearchMode};

	/// `file_read` as Agents call it: a Working Area or Reference file by
	/// `file_id`, or a Scratch Space file by `path` (#745).
	#[derive(schemars::JsonSchema)]
	#[serde(deny_unknown_fields)]
	#[allow(dead_code)]
	struct ToolFileRead {
		/// A Working Area or Reference file. Leave it out to read `path`.
		file_id: Option<uuid::Uuid>,
		/// A file in the Scratch Space, relative to its root. Leave out `file_id`.
		path: Option<String>,
		thread_id: Option<uuid::Uuid>,
		area_id: Option<uuid::Uuid>,
		representation: Option<Representation>,
		offset: Option<usize>,
		max_bytes: Option<usize>,
		expected_digest: Option<String>,
	}

	/// Where `file_search` looks; `scratch` is the Run's Scratch Space (#745).
	#[derive(schemars::JsonSchema)]
	#[serde(rename_all = "snake_case")]
	#[allow(dead_code)]
	enum ToolFileScope {
		Working,
		References,
		Received,
		Scratch,
	}

	/// `file_search` as Agents call it (#745).
	#[derive(schemars::JsonSchema)]
	#[serde(deny_unknown_fields)]
	#[allow(dead_code)]
	struct ToolFileSearch {
		/// May be empty in `path` mode, which then lists every path in the scope.
		query: String,
		mode: SearchMode,
		scope: ToolFileScope,
		path: Option<String>,
		/// Scratch Space only: a glob such as `src/*.rs` the whole path must match.
		glob: Option<String>,
		cursor: Option<String>,
		limit: Option<usize>,
	}

	[
		(
			"file_read",
			"Read authorized text or metadata. Give file_id for a Working Area or Reference file, or path for a file in the Scratch Space your commands run in (text only, continue with next_offset). Set thread_id and area_id together to read a Subnode you created. Use model_input with an exact digest to include an image or audio file in the next model inference only.",
			schema::<ToolFileRead>(),
		),
		(
			"file_search",
			"Search authorized files with located provenance and revision-bound continuation. In path mode an empty query lists every path in the scope. scope=scratch searches the Scratch Space your commands run in (literal, regex or path mode, optional glob); its results have no cursor.",
			schema::<ToolFileSearch>(),
		),
	]
	.into_iter()
	.map(|(name, description, parameters)| (name.to_owned(), ToolSpec { name: name.into(), description: description.into(), parameters }))
	.collect()
}
/// The Skill tool declarations that took a required Skill digest, before #1844.
pub(crate) fn digest_skill_specifications() -> BTreeMap<String, ToolSpec> {
	use super::skills::SkillList;

	#[derive(schemars::JsonSchema)]
	#[serde(deny_unknown_fields)]
	#[schemars(rename = "SkillLoad")]
	#[allow(dead_code)]
	struct DigestSkillLoad {
		skill_id: uuid::Uuid,
		expected_digest: String,
	}

	#[derive(schemars::JsonSchema)]
	#[serde(deny_unknown_fields)]
	#[schemars(rename = "SkillRead")]
	#[allow(dead_code)]
	struct DigestSkillRead {
		skill_id: uuid::Uuid,
		digest: String,
		path: String,
		/// Zero-based Unicode scalar-value position in the text file.
		offset: Option<usize>,
		/// Maximum scalar values; encoded-byte resource limits apply independently.
		max_chars: Option<usize>,
	}

	let legacy_reader = crate::tool::builtins()
		.get("skill_read")
		.expect("legacy Skill reader")
		.specification()
		.parameters;
	[
		("skill_list", SKILL_LIST_DESCRIPTION, schema::<SkillList>()),
		(
			"skill_load",
			SKILL_LOAD_DESCRIPTION,
			schema::<DigestSkillLoad>(),
		),
		(
			"skill_read",
			SKILL_READ_DESCRIPTION,
			json!({"oneOf":[schema::<DigestSkillRead>(),legacy_reader]}),
		),
	]
	.into_iter()
	.map(|(name, description, parameters)| {
		(
			name.to_owned(),
			ToolSpec {
				name: name.into(),
				description: description.into(),
				parameters,
			},
		)
	})
	.collect()
}

const SKILL_LIST_DESCRIPTION: &str =
	"List pinned Skill metadata. Select by UUID and origin because names can collide.";
const SKILL_LOAD_DESCRIPTION: &str = "Load complete immutable Skill instructions and inventory. Loading never executes scripts or raises permissions.";
const SKILL_READ_DESCRIPTION: &str =
	"Read a bounded pinned Skill file or an exact legacy Registry Skill.";

/// Provider implementation inventory; capability availability comes from Bindings.
pub(crate) fn implementations() -> BTreeMap<String, Arc<dyn Tool>> {
	let mut tools = BTreeMap::<String, Arc<dyn Tool>>::new();
	use super::{
		approvals::Outbound,
		contracts::*,
		python::Python,
		skills::{SkillList, SkillLoad, SkillRead},
	};
	use crate::apps::execution::capabilities::serializers::contracts as pod;
	for (name, description, mut parameters) in [
		(
			"file_search",
			"Search authorized files with located provenance and revision-bound continuation. In path mode an empty query lists every path in the scope. scope=reference_documents searches your Reference Documents. scope=drive searches authorized Node Drives. scope=scratch searches the Scratch Space your commands run in (literal, regex or path mode, optional glob). A search returns what it found within a few seconds and the page size; continue it with next_cursor.",
			schema::<pod::ToolFileSearch>(),
		),
		(
			"file_read",
			"Read authorized text or metadata. Give file_id for a Reference file, or path for a file relative to the Scratch Space root. Give scope=reference_documents with a file_id from your Reference Documents' table of contents to read one of them. Use drive={node,path,version?} to read a Drive File. Set pin_snapshot to pin its version for this Run, or snapshot_prefix to read the pinned directory manifest. Drive reads track files, absence and requested prefix membership for publication. Continue text reads with next_offset. Use model_input to select a Scratch Space image, or use it with the exact digest of a Reference or Drive file. Use representation=page_image to see a PDF or Word page, PowerPoint slide, or Excel sheet. For a Thread Attachment give attachment_id. Pages start at 1. For Excel use visual.list_sheets if you need the worksheet names, then give visual.sheet and either page (printed page) or visual.cell_range (A1 range). Skip hidden slides unless explicitly requested with visual.include_hidden. Open a requested location directly. Otherwise use text search to find candidate pages when available. If text search cannot locate a page, inspect locations sequentially within the Run budget. Report which pages were examined if the search is incomplete. A text-only model gets extracted page text and should identify visual details it could not verify.",
			schema::<pod::ToolFileRead>(),
		),
		(
			"drive_publish",
			"Publish selected Scratch Space files to your Node Drive. Supply base_version for each destination path, or new for a new file, and an explicit index selector or none. Managed Drive inputs are checked at commit. Shell and external reads are outside that guarantee. Optional csv_keys maps destination CSV paths to their key columns. Use drive_publish_status for a background publication.",
			schema::<aidash_domain::drive::Publish>(),
		),
		(
			"drive_publish_status",
			"Read the progress or result of a Drive publication by this Task.",
			schema::<crate::apps::drives::tools::Status>(),
		),
		(
			"drive_search",
			"Search authorized Drive passages and paths by meaning. The optional node limits the search to one Node Drive. The result has semantic.state: available, or unavailable with a reason (embedding_not_configured or embedding_provider_unbound) when only name and path matches could be returned.",
			schema::<crate::apps::drives::tools::Search>(),
		),
		(
			"drive_copy",
			"Copy a Drive file into your Scratch Space at /work/shared/drive/<path>, so your commands can open it. Refused with copy_would_disclose when someone who can read the Scratch Space could not read the file; read it in place with file_read drive={...} instead.",
			schema::<crate::apps::drives::copy::Copy>(),
		),
		(
			"process_list",
			"List this Run's timed Background processes, processes that commands left running (the results name them in left_running), and Live previews.",
			schema::<pod::ProcessList>(),
		),
		(
			"process_log",
			"Read a Background process's stdout or stderr. Without offset it returns the last limit bytes; continue with next_offset.",
			schema::<pod::ProcessLog>(),
		),
		(
			"process_stop",
			"Stop one of this Run's Background processes.",
			schema::<pod::ProcessStop>(),
		),
		(
			"document_read",
			"Extract the text of a DOCX, XLSX, PPTX or PDF in Scratch Space to a new .txt file. Copy a Thread attachment with attachment_copy first. Paths are relative to the Scratch Space root. Read the result with file_read in Scratch scope. Use the current area revision (a new area starts at 1).",
			schema::<aidash_application::capabilities::files::documents::Convert>(),
		),
		(
			"document_create",
			"Create a new DOCX, XLSX, PPTX or PDF in Scratch Space. Source is UTF-8 plain text, or CSV for XLSX. For PPTX use blank lines to separate slides and the first line of each slide as its title. Paths are relative to the Scratch Space root. Use the current area revision (a new area starts at 1).",
			schema::<aidash_application::capabilities::files::documents::Convert>(),
		),
		(
			"document_poll",
			"Wait for an existing document_read or document_create operation and see its result.",
			schema::<OperationInput>(),
		),
		(
			"document_cancel",
			"Cancel a document_read or document_create operation. A file already written remains in Scratch Space.",
			schema::<OperationInput>(),
		),
		(
			"shell",
			"Start a Shell operation. Set background to true and provide timeout_seconds to keep it running without waiting. Set notify_on_exit to receive a Task input when it ends. wait_seconds defaults to 300 for foreground commands and zero for Background processes, and is capped at 3600. Commands start in the Thread or Duty directory in the Scratch Space. Cancellation cannot undo earlier effects.",
			schema::<Shell>(),
		),
		(
			"shell_poll",
			"Wait for a Shell operation without polling in a loop. wait_seconds defaults to 300, is capped at 3600, and zero returns immediately. Use next_offset for later output.",
			schema::<OperationInput>(),
		),
		(
			"shell_cancel",
			"Cancel a Shell operation; wait for physical termination confirmation.",
			schema::<OperationInput>(),
		),
		(
			"code_interpreter",
			"Execute in the live isolated Python kernel and wait for completion without another model call. wait_seconds defaults to 300, is capped at 3600, and zero returns immediately. Pass the previous result's session_id as expected_session_id when relying on variables or imports. On SESSION_RESET, rebuild state using the new ID if supplied, or omit expected_session_id to start fresh. Cells start in the Thread or Duty directory in the Scratch Space. Saved files survive heap loss.",
			schema::<Python>(),
		),
		(
			"python_poll",
			"Wait for Python execution without polling in a loop. wait_seconds defaults to 300, is capped at 3600, and zero returns immediately. Use next_offset for later output.",
			schema::<OperationInput>(),
		),
		(
			"python_cancel",
			"Cancel Python execution; earlier filesystem effects may remain.",
			schema::<OperationInput>(),
		),
		(
			"outbound_get",
			"Request a bounded HTTPS GET through the policy broker. Reuse the idempotency key to inspect approval or results; direct sandbox networking remains denied.",
			schema::<Outbound>(),
		),
		(
			"apply_patch",
			"Apply a Codex add/update/delete patch to paths relative to the Scratch Space root.",
			schema::<Patch>(),
		),
		(
			"live_preview_start",
			"Start this Run's Live preview: a long-lived Web server in the Task’s Scratch folder. 'port' must be the Deployment's preview Pod port (preview.pod_port); any other port is refused. Waits up to 120 s for the port and returns its status and a bounded startup log, never a viewing address. Starting replaces a running preview.",
			schema::<LivePreviewStart>(),
		),
		(
			"live_preview_stop",
			"Stop this Run's Live preview.",
			schema::<LivePreviewStop>(),
		),
		(
			"mcp_stdio",
			"Lets the stdio MCP servers of this Agent's plugins run in the Run's Execution Pod. Call their tools by the names they were given; this tool does nothing itself.",
			json!({"type":"object","properties":{},"additionalProperties":false}),
		),
		("skill_list", SKILL_LIST_DESCRIPTION, schema::<SkillList>()),
		("skill_load", SKILL_LOAD_DESCRIPTION, schema::<SkillLoad>()),
		("skill_read", SKILL_READ_DESCRIPTION, schema::<SkillRead>()),
	] {
		if name == "skill_read" {
			let legacy = crate::tool::builtins()
				.get("skill_read")
				.expect("legacy Skill reader")
				.specification()
				.parameters;
			parameters = json!({"oneOf":[parameters,legacy]});
		}
		tools.insert(
			name.into(),
			Arc::new(CoreTool {
				name,
				contract: aidash_domain::tool::builtin_contract(name).expect("declared core tool"),
				description: description.into(),
				schema: parameters,
			}),
		);
	}
	let external_agent = aidash_application::external_agent::specification();
	let name = aidash_domain::external_agent::TOOL;
	tools.insert(
		name.into(),
		Arc::new(CoreTool {
			name,
			contract: aidash_domain::tool::builtin_contract(name)
				.expect("declared External Agent tool"),
			description: external_agent.description.into(),
			schema: external_agent.parameters,
		}),
	);
	// The Agent Browser's tools: the pinned Playwright MCP declarations and the handover.
	for (name, description, parameters) in aidash_application::browser::specifications() {
		let name: &'static str = aidash_domain::browser::FORWARDED_TOOLS
			.iter()
			.chain([&aidash_domain::browser::HANDOVER_TOOL])
			.find(|tool| **tool == name)
			.expect("a declared browser tool");
		tools.insert(
			name.into(),
			Arc::new(CoreTool {
				name,
				contract: aidash_domain::tool::builtin_contract(name).expect("declared core tool"),
				description: description.into(),
				schema: parameters,
			}),
		);
	}
	tools
}

#[cfg(test)]
#[path = "../tests/services_tools_tests.rs"]
mod tests;
