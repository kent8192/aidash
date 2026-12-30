//! Node declarations are immutable catalog documents, independent of tenant grants.
use crate::{Result, ports::registry::DefinitionWriter, registry::DefinitionValidation};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	decision::{
		AnswerType, DECISIONS, DeciderConfig, DeciderRoute, Hook, Mode, Probability, StateBudget,
		policy::StateRetention,
	},
	registry::{
		EntityRef, Entry,
		bindings::{DEFAULT_TOOLS, EXPOSURE_TOOLS, REQUIRED_TOOLS, pre_scratch_tool_version},
		fields::{AGENT_SYSTEM, OnSystem},
	},
	tool::providers::core_descriptor,
};
use serde_json::json;
pub mod agents;
pub mod conductor;
pub mod configurator;
pub(crate) mod internal_memory;
mod preinstalled;
pub(crate) mod skills;

/// Decode an Agent definition that a builder of this release wrote. The JSON
/// stays as written, because published versions keep their bytes, but it may set
/// only what [`AGENT_SYSTEM`] lets a builder choose (ADR 0249).
fn agent_definition(definition: serde_json::Value) -> Result<Entry> {
	let entry: Entry = serde_json::from_value(definition)?;
	let chosen = |field: &str| {
		AGENT_SYSTEM
			.iter()
			.any(|(name, class)| *name == field && *class == OnSystem::Chosen)
	};
	let refused = entry
		.config
		.as_object()
		.and_then(|config| config.keys().find(|field| !chosen(field.as_str())).cloned());
	if let Some(field) = refused {
		return Err(crate::Error::Invalid(format!(
			"the system Agent {} sets {field}, which AGENT_SYSTEM does not let it choose",
			entry.id
		)));
	}
	Ok(entry)
}

/// Run-only subjects installed alongside the Configurator for each live Node.
pub fn agent_subjects() -> impl Iterator<Item = (&'static str, &'static str)> {
	conductor::INSTALLED
		.into_iter()
		.map(|version| (conductor::ID, version))
		.chain(agents::IDS.map(|id| (id, agents::VERSION)))
		.chain(std::iter::once((
			agents::SCRIPT_RUNNER_ID,
			agents::SCRIPT_RUNNER_VERSION,
		)))
}

/// Install each release-owned Agent as a Run-only subject. Built-in workers use
/// the ordinary Agent groups. The Conductor borrows the requester's subject chain.
pub fn install_subjects(
	bundle: &mut aidash_domain::policy::PolicyBundle,
	node: &aidash_domain::nodes::NodeAddress,
) -> bool {
	let mut changed = configurator::install_subject(bundle, node);
	let worker_groups =
		aidash_domain::identity::tenant_administration::default_agent_groups(bundle);
	for (agent, version) in agent_subjects() {
		let id = aidash_domain::qualified_agent(node, agent, version);
		if let std::collections::btree_map::Entry::Vacant(slot) = bundle.subjects.entry(id) {
			slot.insert(aidash_domain::policy::Subject {
				kind: aidash_domain::policy::SubjectKind::Agent,
				node: Some(node.node.clone()),
				groups: if agent == conductor::ID {
					Default::default()
				} else {
					worker_groups.clone()
				},
				roles: Default::default(),
				enabled: true,
				delegated_by: None,
				attributes: json!({}),
			});
			changed = true;
		}
	}
	changed
}

/// The Decider that judges pending Tool calls in the Auto Approval Mode (ADR 0077).
pub const APPROVAL_DECIDER_ID: &str = "aidash.approval-decider";
pub const APPROVAL_DECIDER_VERSION: &str = "1.0.0";

/// Every system builtin operation of either Exposure policy, in seeding order.
pub fn operations() -> impl Iterator<Item = &'static str> {
	REQUIRED_TOOLS
		.iter()
		.chain(DEFAULT_TOOLS)
		.chain(EXPOSURE_TOOLS)
		.copied()
		.chain([TASK_ASSIGN, "setting_request"])
		.chain(SUBNODE_TOOLS.iter().copied())
		.chain(JOURNAL_TOOLS.iter().copied())
		.chain(NODE_TOOLS.iter().copied())
		.chain(NOTIFY_TOOLS.iter().copied())
		.chain(EVENT_TOOLS.iter().copied())
		.chain(COLLECTION_TOOLS.iter().copied())
		.chain(aidash_domain::tool::configurator::TOOLS.iter().copied())
		.chain(aidash_domain::tool::conductor::TOOLS.iter().copied())
		// The pinned 0.1.3/0.1.4 Conductors still bind `topology_search`.
		.chain(
			aidash_domain::tool::conductor::LEGACY_TOOLS
				.iter()
				.copied()
				.filter(|name| !aidash_domain::tool::conductor::TOOLS.contains(name)),
		)
		.chain(aidash_domain::tool::conductor::TASK_PLAN_TOOLS.iter().copied())
		.chain(aidash_domain::tool::conductor::REQUEST_TOOLS.iter().copied())
		.chain(["queue_wave_read", aidash_domain::tool::conductor::BREAKER_RESUME])
		.chain(aidash_domain::tool::conductor::DECISION_TOOLS.iter().copied())
		// The Workspace tools the Thread tools replace (#1008): saved Agent
		// versions pin them, so they stay declared with their original bytes.
		.chain(aidash_domain::tool::thread_tools::WORKSPACE_TOOLS)
}

/// Sending an event to another Node's Duty (#1013). An Agent definition binds
/// it explicitly; it is not a default tool, so no saved Agent changes.
pub const NOTIFY_TOOLS: &[&str] = &["duty_notify"];

/// Topic & Delayed Event tools under `core.duties@1` (#1656). Bound
/// explicitly so `DEFAULT_TOOLS` and saved Agents stay untouched.
pub const EVENT_TOOLS: &[&str] = &["event_emit", "event_cancel"];

/// Versioned Collection tools under `core.collections@1` (#1655). Bound
/// explicitly so `DEFAULT_TOOLS` and saved Agents stay untouched.
pub const COLLECTION_TOOLS: &[&str] = &[
	"collection_create",
	"collection_rule_set",
	"record_query",
	"record_write",
];

/// The `core.nodes@1` operations (#1012, ADR 0143). An Agent definition binds
/// them explicitly, like the Subnode tools: they are not default tools, so
/// they cost no request bytes for the many Agents whose root person cannot
/// create Nodes.
pub const NODE_TOOLS: &[&str] = &["node_create", "node_delete"];

/// Journal retrieval is seeded for later exposure after offloading.
pub const JOURNAL_TOOLS: &[&str] = aidash_domain::context::journal_query::TOOLS;

/// Select the Run's Journal capabilities from the Deployment's Runner configuration.
pub fn journal_tools(has_runner: bool) -> &'static [&'static str] {
	if has_runner {
		&["journal_query"]
	} else {
		&["journal_search", "journal_read"]
	}
}

/// Explicitly bound Subnode operations, seeded after the legacy and Exposure tools.
pub const SUBNODE_TOOLS: &[&str] = &[
	"subnode_create",
	"subnode_task",
	"subnode_add_member",
	"subnode_remove_member",
	"delete_subnode",
	// The former name of `delete_subnode`, kept so pinned Agents resolve it.
	"subnode_dissolve",
	"subnode_message",
];

/// Starts a generation inside Aidash only, so it is an ordinary built-in that
/// needs no Catalog Approval.
const TASK_ASSIGN: &str = "task_assign";

pub fn entries(validation: &DefinitionValidation, node: &str) -> Result<Vec<Entry>> {
	let specifications = validation.node_specifications();
	let mut entries = Vec::new();
	for operation in operations() {
		let spec = specifications.get(operation).ok_or_else(|| {
			crate::Error::Invalid(format!(
				"system provider has no declaration for {operation}"
			))
		})?;
		let entry = Entry {
			binding_normalization: None,
			installation: None,
			id: format!("aidash.{operation}"),
			version: aidash_domain::registry::bindings::QualifiedRef::builtin(node, operation)
				.version,
			kind: "tool".into(),
			name: std::collections::BTreeMap::from([("en".into(), operation.to_string())]),
			description: std::collections::BTreeMap::from([(
				"en".into(),
				spec.description.clone(),
			)]),
			capabilities: vec![operation.to_string()],
			tags: vec!["system".into()],
			languages: vec![],
			schema: spec.parameters.clone(),
			config: serde_json::to_value(core_descriptor(node, operation)?)?,
		};
		entries.push(entry);
	}
	Ok(entries)
}

/// Keep the original immutable declarations available to admitted Runs and
/// existing Tenants when the workspace tools gain attachment support.
pub fn legacy_workspace_entries(
	validation: &DefinitionValidation,
	node: &str,
) -> Result<Vec<Entry>> {
	let mut entries: Vec<_> = entries(validation, node)?
		.into_iter()
		.filter(|entry| {
			matches!(
				entry.id.as_str(),
				"aidash.workspace_read" | "aidash.workspace_observe" | "aidash.workspace_message"
			)
		})
		.collect();
	for entry in &mut entries {
		entry.version = "1.0.0".into();
		let (description, schema) = match entry.id.as_str() {
			"aidash.workspace_message" => (
				"Send a message to the human and other agents sharing this workspace.",
				json!({"type":"object","required":["content"],"properties":{"content":{"type":"string"}},"additionalProperties":false}),
			),
			"aidash.workspace_observe" => (
				"Read a bounded summary of goal, tasks, artifact references, messages and recent event metadata. Use workspace_read for full records. Collections have separate totals and next_offset; events/messages are newest first. Refresh pagination if the workspace changes.",
				json!({"type":"object","properties":{"offset":{"type":"integer","minimum":0},"limit":{"type":"integer","minimum":1,"maximum":50}},"additionalProperties":false}),
			),
			"aidash.workspace_read" => (
				"Read one accessible workspace record by kind and exact ID. Returns a JSON text chunk, total_chars and next_offset; concatenate chunks in offset order to recover the full record. The returned chunk is capped to fit the active request budget. If budget_limited is true, continue from next_offset on a later turn; if deferred is true, stop reading until that later turn.",
				json!({"type":"object","required":["kind","id"],"properties":{"kind":{"enum":["workspace","task","artifact","message","event"]},"id":{"type":"string"},"offset":{"type":"integer","minimum":0},"max_chars":{"type":"integer","minimum":0,"maximum":16000}},"additionalProperties":false}),
			),
			_ => unreachable!(),
		};
		entry.description.insert("en".into(), description.into());
		entry.schema = schema;
	}
	let mut attachment_reader = entries
		.iter()
		.find(|entry| entry.id == "aidash.workspace_read")
		.unwrap()
		.clone();
	attachment_reader.version = "1.0.1".into();
	attachment_reader.description.insert("en".into(), "Read one accessible workspace record by kind and exact ID. Messages list Thread Attachment metadata without bytes. Use kind=attachment to read metadata or representation=model_input to select media for the next inference; use attachment_copy to save one in the Working Area. Other records return a JSON text chunk, total_chars and next_offset; concatenate chunks in offset order to recover the full record. The returned chunk is capped to fit the active request budget. If budget_limited is true, continue from next_offset on a later turn; if deferred is true, stop reading until that later turn.".into());
	attachment_reader.schema = json!({"type":"object","required":["kind","id"],"properties":{"kind":{"enum":["workspace","task","artifact","message","event","attachment"]},"id":{"type":"string"},"representation":{"enum":["metadata","model_input"]},"offset":{"type":"integer","minimum":0},"max_chars":{"type":"integer","minimum":0,"maximum":16000}},"additionalProperties":false});
	entries.push(attachment_reader);
	// The Thread Attachment versions as they were before Thread Attachment
	// images could be described and searched (#622 part 2).
	let mut file_poster = entries
		.iter()
		.find(|entry| entry.id == "aidash.workspace_message")
		.unwrap()
		.clone();
	file_poster.version = "1.0.1".into();
	file_poster.description.insert("en".into(), "Send a message to the human and other agents sharing this workspace. Optionally attach snapshots of up to eight current Working Area files by path (8 MiB total).".into());
	file_poster.schema = json!({"type":"object","required":["content"],"properties":{"content":{"type":"string"},"files":{"type":"array","maxItems":8,"items":{"type":"string"}}},"additionalProperties":false});
	entries.push(file_poster);
	let mut file_search = self::entries(validation, node)?
		.into_iter()
		.find(|entry| entry.id == "aidash.workspace_search")
		.ok_or_else(|| crate::Error::Invalid("system provider has no workspace_search".into()))?;
	file_search.version = "1.0.0".into();
	file_search.description.insert("en".into(), "Search the Workspace index by text or by an image in your own Working Area. Image matches are File pointers; open a match with workspace_read.".into());
	file_search.schema = json!({"type":"object","properties":{"query":{"type":"string"},"image":{"type":"object","required":["area_id","generation","file_id","path","expected_digest"],"properties":{"area_id":{"type":"string"},"generation":{"type":"integer","minimum":1},"file_id":{"type":"string"},"path":{"type":"string"},"expected_digest":{"type":"string"}},"additionalProperties":false},"limit":{"type":"integer","minimum":1,"maximum":20},"max_tokens":{"type":"integer","minimum":1,"maximum":32768}},"additionalProperties":false});
	entries.push(file_search);
	Ok(entries)
}

fn archive_scratch_specs()
-> Result<std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec>> {
	Ok(serde_json::from_str(include_str!(
		"system/legacy/scratch_tool_specs.json"
	))?)
}

/// Keep the last immutable tool revisions from before Working Area retirement.
pub fn pre_scratch_entries(validation: &DefinitionValidation, node: &str) -> Result<Vec<Entry>> {
	let mut archived = archive_scratch_specs()?;
	archived.extend(validation.pre_scratch_node_specifications());
	let mut entries = entries(validation, node)?;
	entries
		.retain(|entry| pre_scratch_tool_version(entry.id.trim_start_matches("aidash.")).is_some());
	for entry in &mut entries {
		let operation = entry.id.trim_start_matches("aidash.");
		entry.version = pre_scratch_tool_version(operation)
			.expect("filtered revision")
			.into();
		if let Some(specification) = archived.get(operation) {
			entry
				.description
				.insert("en".into(), specification.description.clone());
			entry.schema = specification.parameters.clone();
		}
	}
	Ok(entries)
}

/// The declarations of the file tools before they reached the Scratch Space
/// (#745). The Drive file tools have their own 1.1.0 declarations.
pub fn legacy_file_entries(validation: &DefinitionValidation, node: &str) -> Result<Vec<Entry>> {
	let legacy = validation.legacy_node_specifications();
	let archived = archive_scratch_specs()?;
	let mut old: Vec<Entry> = entries(validation, node)?
		.into_iter()
		.filter(|entry| {
			matches!(
				entry.id.as_str(),
				"aidash.file_read" | "aidash.file_search" | "aidash.attachment_copy"
			)
		})
		.collect();
	for entry in &mut old {
		entry.version = "1.0.0".into();
		let operation = entry.id.trim_start_matches("aidash.");
		if operation == "attachment_copy" {
			entry
				.description
				.insert("en".into(), ATTACHMENT_COPY_1_0_0.into());
			entry.schema = archived["attachment_copy"].parameters.clone();
		} else if let Some(spec) = legacy.get(operation) {
			entry
				.description
				.insert("en".into(), spec.description.clone());
			entry.schema = spec.parameters.clone();
		}
		if operation == "file_search"
			&& let Some(scopes) = entry
				.schema
				.pointer_mut("/properties/scope/enum")
				.and_then(serde_json::Value::as_array_mut)
		{
			scopes.retain(|scope| scope != "reference_documents");
		}
	}
	old.push(pdf_reader_declaration(validation, node)?);
	Ok(old)
}

fn pdf_reader_declaration(validation: &DefinitionValidation, node: &str) -> Result<Entry> {
	let mut reader = entries(validation, node)?
		.into_iter()
		.find(|entry| entry.id == "aidash.file_read")
		.ok_or_else(|| crate::Error::Invalid("missing file_read declaration".into()))?;
	reader.version = "1.2.0".into();
	reader.description.insert("en".into(), "Read authorized text or metadata. Give file_id for a Reference file, or path for a file relative to the Scratch Space root. Give scope=reference_documents with a file_id from your Reference Documents' table of contents to read one of them. Use drive={node,path,version?} to read a Drive file. Continue text reads with next_offset. Use model_input to select a Scratch Space image, or use it with the exact digest of a Reference or Drive file. Use page_image with page (counted from 1) to see one page of a PDF Reference file, Reference Document or Drive file as an image in the next inference, for pages whose text is missing or whose layout matters.".into());
	if let Some(props) = reader
		.schema
		.get_mut("properties")
		.and_then(serde_json::Value::as_object_mut)
	{
		props.remove("visual");
		props.remove("attachment_id");
		props.remove("pin_snapshot");
		props.remove("snapshot_prefix");
		if let Some(page) = props.get_mut("page") {
			page["description"] =
				json!("With representation=page_image: the PDF page to draw, counted from 1.");
		}
	}
	Ok(reader)
}

const ATTACHMENT_COPY_1_0_0: &str = "Copy a visible Thread Attachment into the Working Area. Supply the current area revision and a unique idempotency key. The File records its source message and attachment.";

/// The declarations deployed before Journal ranges were added to these tools.
pub fn legacy_journal_entries(validation: &DefinitionValidation, node: &str) -> Result<Vec<Entry>> {
	let mut old = entries(validation, node)?
		.into_iter()
		.filter(|entry| {
			matches!(
				entry.id.as_str(),
				"aidash.subnode_task" | "aidash.task_assign" | "aidash.workspace_wait"
			)
		})
		.collect::<Vec<_>>();
	for entry in &mut old {
		entry.version = "1.0.0".into();
		entry.schema = match entry.id.as_str() {
			"aidash.subnode_task" => {
				json!({"type":"object","required":["subnode_id","title","request"],"properties":{"subnode_id":{"type":"string"},"title":{"type":"string"},"request":{"type":"string"}},"additionalProperties":false})
			}
			// Before free-form generation added `draft` (#1012).
			"aidash.task_assign" => {
				entry.description = std::collections::BTreeMap::from([(
					"en".into(),
					"Assign a workspace task to an approved existing agent, or request a generated specialist using an explicitly named generation policy. Generation may wait for human approval. Requires a tenant-scoped execution identity.".into(),
				)]);
				json!({"type":"object","required":["task_id","policy_id","reason"],"properties":{"task_id":{"type":"string"},"policy_id":{"type":"string"},"reason":{"type":"string"}},"additionalProperties":false})
			}
			// Before Duty Triggers could be booked and waits reached 30 days (#1011).
			"aidash.workspace_wait" => {
				entry.description = std::collections::BTreeMap::from([(
					"en".into(),
					"Wait without inference for a Task you created or delegated to finish, block or fail, or for a message or person. The default is 60 minutes while your Tasks remain unfinished and 5 minutes otherwise; the maximum is 60 minutes. The result summarizes changes. For remote Tasks, use workspace_observe to read details after a change.".into(),
				)]);
				json!({"type":"object","properties":{"seconds":{"type":"integer","minimum":1,"maximum":3600}},"additionalProperties":false})
			}
			_ => unreachable!(),
		};
	}
	Ok(old)
}

/// Remove what Task Goals added to a task tool's declaration (#1020).
fn strip_goal(entry: &mut Entry) {
	if let Some(properties) = entry.schema["properties"].as_object_mut() {
		properties.remove("goal");
	}
	if entry.id == "aidash.task_delegate" {
		entry.description.insert(
			"en".into(),
			"Offer an existing workspace task to the explicitly selected local or remote agent."
				.into(),
		);
		entry.schema["required"] = json!(["task_id", "node_id", "agent"]);
		entry.schema.as_object_mut().unwrap().remove("anyOf");
	}
}

/// Keep the bytes of earlier immutable tool declarations already in the Registry.
pub fn legacy_goal_entries(validation: &DefinitionValidation, node: &str) -> Result<Vec<Entry>> {
	let mut old = Vec::new();
	for mut entry in entries(validation, node)? {
		match entry.id.as_str() {
			"aidash.workspace_observe" => {
				entry.version = "1.0.1".into();
				if let Some(description) = entry.description.get_mut("en") {
					*description = description.replace(
						"summary of tasks, messages",
						"summary of goal, tasks, artifact references, messages",
					);
				}
			}
			"aidash.thread_observe" => {
				entry.version = "1.0.0".into();
				if let Some(description) = entry.description.get_mut("en") {
					*description = description.replace(
						"its tasks, messages",
						"its tasks, artifact references, messages",
					);
				}
			}
			// The Task Model versions, from before Task Goals.
			"aidash.task_create" | "aidash.task_delegate" | "aidash.subnode_task" => {
				entry.version = if entry.id == "aidash.subnode_task" {
					"1.2.0"
				} else {
					"1.1.0"
				}
				.into();
				strip_goal(&mut entry);
			}
			_ => continue,
		}
		old.push(entry);
	}
	Ok(old)
}

/// The tool schemas an Agent could pin before Task Models were introduced.
/// They also predate Task Goals.
pub fn legacy_task_model_entries(
	validation: &DefinitionValidation,
	node: &str,
) -> Result<Vec<Entry>> {
	let mut legacy = Vec::new();
	for mut entry in entries(validation, node)? {
		let version = match entry.id.as_str() {
			"aidash.subnode_task" => "1.1.0",
			"aidash.task_create"
			| "aidash.task_delegate"
			| "aidash.duty_create"
			| "aidash.duty_update" => "1.0.0",
			_ => continue,
		};
		if matches!(
			entry.id.as_str(),
			"aidash.duty_create" | "aidash.duty_update"
		) {
			let mut saved_topology = entry.clone();
			saved_topology.version = "1.2.0".into();
			let definition = saved_topology.schema["properties"]
				.as_object_mut()
				.expect("Duty tool properties");
			let property = definition.remove("playbook").expect("Playbook input");
			definition.insert("saved_topology".into(), property);
			legacy.push(saved_topology);
			if let Some(properties) = entry.schema["properties"].as_object_mut() {
				properties.remove("playbook");
			}
			let mut before_topologies = entry.clone();
			before_topologies.version = "1.1.0".into();
			legacy.push(before_topologies);
		}
		strip_goal(&mut entry);
		if entry.id == "aidash.task_create" {
			entry.description.insert("en".into(),"Decompose a goal or task. Create a subtask in this workspace; returns its ID. Delegate it next. A subtask nobody is given is abandoned when this Run finishes.".into());
		}
		if let Some(props) = entry.schema["properties"].as_object_mut() {
			for key in ["model", "reasoning_effort", "task_model", "assignee"] {
				props.remove(key);
			}
		}
		if let Some(defs) = entry
			.schema
			.get_mut("$defs")
			.and_then(|v| v.as_object_mut())
		{
			defs.remove("TaskModel");
			defs.remove("ReasoningEffort");
		}
		entry.version = version.into();
		legacy.push(entry);
	}
	Ok(legacy)
}

pub fn legacy_exposure_entries(
	validation: &DefinitionValidation,
	node: &str,
) -> Result<Vec<Entry>> {
	let mut legacy = Vec::new();
	for entry in entries(validation, node)? {
		// Pre-0138 (1.0.0) and ADR 0272 (1.1.0) exposure declarations required
		// `digest` from the model on load/asset_read and described it on search/describe.
		let versions: &[(&str, &str, serde_json::Value)] = match entry.id.as_str() {
			"aidash.capability_search" => &[(
				"1.0.0",
				"Search this agent's Discoverable capabilities (tools and Skills) by keywords; an empty query lists all. Results give each alias, kind, summary, digest and whether it is loaded. Continue with next_cursor when truncated.",
				entry.schema.clone(),
			)],
			"aidash.capability_describe" => &[
				(
					"1.0.0",
					"Describe one Discoverable capability by alias: its exact identity and digest, the full tool definition or Skill file inventory, and the bytes it uses of its exposure budget.",
					entry.schema.clone(),
				),
				(
					"1.1.0",
					"Describe one Discoverable capability by alias: its exact identity and digest, the full tool definition or Skill file inventory, and its measured byte size.",
					entry.schema.clone(),
				),
			],
			"aidash.capability_load" => &[
				(
					"1.0.0",
					"Load a Discoverable capability by alias and digest. A loaded tool can be called and loaded Skill instructions appear from the next request. Loading never evicts anything; when the budget is exceeded, unload a capability first.",
					json!({"type":"object","required":["alias","digest"],"properties":{"alias":{"type":"string"},"digest":{"type":"string"}},"additionalProperties":false}),
				),
				(
					"1.1.0",
					"Load a Discoverable capability by alias and digest. A loaded tool can be called and loaded Skill instructions appear from the next request.",
					json!({"type":"object","required":["alias","digest"],"properties":{"alias":{"type":"string"},"digest":{"type":"string"}},"additionalProperties":false}),
				),
			],
			"aidash.skill_asset_read" => &[(
				"1.0.0",
				"Read a file packaged with a Skill by its capability alias, digest and relative path. Continue from next_offset when present. Binary files return metadata only.",
				json!({"type":"object","required":["alias","digest","path"],"properties":{"alias":{"type":"string"},"digest":{"type":"string"},"path":{"type":"string"},"offset":{"type":"integer","minimum":0},"max_chars":{"type":"integer","minimum":1}},"additionalProperties":false}),
			)],
			_ => continue,
		};
		for (version, description, schema) in versions {
			let mut old = entry.clone();
			old.version = (*version).into();
			old.description.insert("en".into(), (*description).into());
			old.schema = schema.clone();
			legacy.push(old);
		}
	}
	Ok(legacy)
}

/// The `human_request` versions beside 1.1.0, which every Agent requires.
/// 1.0.0 predates a person Participant in a Topology (stage 3 of #1271), so its
/// schema has no `participant`. 1.2.0 asks about a lost tool call (ADR 0240);
/// only the current Conductor binds it.
pub fn pinned_human_entries(validation: &DefinitionValidation, node: &str) -> Result<Vec<Entry>> {
	let mut pinned = Vec::new();
	for mut entry in entries(validation, node)? {
		if entry.id != "aidash.human_request" {
			continue;
		}
		let mut lost_call = entry.clone();
		lost_call.version = aidash_domain::tool::conductor::LOST_CALL_HUMAN_REQUEST.into();
		crate::tools::conductor::add_uncertain_call(&mut lost_call.schema);
		entry.version = "1.0.0".into();
		if let Some(properties) = entry.schema["properties"].as_object_mut() {
			properties.remove("participant");
		}
		pinned.extend([entry, lost_call]);
	}
	Ok(pinned)
}

fn legacy_conducted_tool_entries(
	validation: &DefinitionValidation,
	node: &str,
) -> Result<Vec<Entry>> {
	let specs: std::collections::BTreeMap<String, aidash_domain::provider::ToolSpec> =
		serde_json::from_str(include_str!("system/legacy/conducted_tool_specs.json"))?;
	let descriptions: std::collections::BTreeMap<String, String> = serde_json::from_str(
		include_str!("system/legacy/topology_descriptions_1_0_0.json"),
	)?;
	let playbook_specs: std::collections::BTreeMap<
		String,
		(String, aidash_domain::provider::ToolSpec),
	> = serde_json::from_str(include_str!("system/legacy/playbook_tool_specs.json"))?;
	let prior_goal: aidash_domain::provider::ToolSpec =
		serde_json::from_str(include_str!("system/legacy/goal_propose_1_1_0.json"))?;
	// Version 1.1 embedded the written Threads schema in all three tool
	// descriptions before a Node seat could also name a remote Agent.
	let participant = &aidash_domain::topology::schema()["$defs"]["TopologyParticipant"];
	let mut prior_participant = participant.clone();
	let node_fields = prior_participant["anyOf"]
		.as_array_mut()
		.and_then(|seats| {
			seats
				.iter_mut()
				.find(|seat| seat["properties"].get("node").is_some())
		})
		.and_then(|seat| seat["properties"].as_object_mut())
		.expect("a Topology has a Node seat");
	node_fields.retain(|name, _| name != "agent");
	let participant = serde_json::to_string(participant)?;
	let prior_participant = serde_json::to_string(&prior_participant)?;
	let mut legacy = Vec::new();
	for mut entry in entries(validation, node)? {
		let operation = entry.id.trim_start_matches("aidash.");
		// A Topology holds Duties since 0.1.19 (#1659, ADR 0266). Freeze 1.5.0
		// (Fold Verification + `duty_observation`, Conductor 0.1.18) and 1.4.0
		// (pre-Fold Verification + `duty_observation`, Conductor 0.1.17).
		if let Some(version) = crate::tools::conductor::version_before_duties(operation) {
			let description = crate::tools::conductor::description_before_duties(operation)
				.expect("a tool with an earlier document describes it");
			entry.description.insert("en".into(), description);
			let mut frozen = entry.clone();
			frozen.version = version.into();
			legacy.push(frozen);
		}
		if let Some(description) =
			crate::tools::conductor::description_before_fold_verification(operation)
		{
			entry.description.insert("en".into(), description);
			let mut frozen = entry.clone();
			frozen.version = "1.4.0".into();
			legacy.push(frozen);
		}
		// Conductor Requests (ADR 0240) added `resolves` (and `dispositions`)
		// to the change tools and a required reason to task_plan_reject. The
		// declaration before them is frozen here, and every earlier version
		// below is derived from it, so their bytes stay as published.
		if let Some(version) = crate::tools::conductor::version_before_requests(operation) {
			crate::tools::conductor::strip_request_fields(operation, &mut entry.schema);
			let mut frozen = entry.clone();
			frozen.version = version.into();
			legacy.push(frozen);
		}
		use crate::tools::conductor::{prior_media_schema, restore_evidence};
		let prior_version = match operation {
			"queue_enqueue" => {
				let fields =
					&mut entry.schema["properties"]["items"]["items"]["oneOf"][1]["properties"];
				fields["inputs"]["items"] = serde_json::json!({"type":"string"});
				let evidence = &mut fields["evidence_requirements"]["items"];
				restore_evidence(evidence);
				evidence["$schema"] =
					serde_json::json!("https://json-schema.org/draft/2020-12/schema");
				evidence["title"] = serde_json::json!("EvidenceRequirement");
				Some("1.1.0")
			}
			"work_return" => {
				entry.schema["properties"]["independent_reading"]["properties"]["source"] =
					serde_json::json!({"type":"string","minLength":1});
				Some("1.1.0")
			}
			"topology_check" | "task_plan_apply" => {
				let description = entry
					.description
					.get_mut("en")
					.expect("English tool description");
				let schema = if operation == "topology_check" {
					&crate::tools::conductor::BEFORE_DUTIES.task_plan
				} else {
					&crate::tools::conductor::BEFORE_DUTIES.change
				};
				*description = description.replace(
					&serde_json::to_string(schema)?,
					&serde_json::to_string(&prior_media_schema(schema))?,
				);
				Some(if operation == "topology_check" {
					"1.3.0"
				} else {
					"1.2.0"
				})
			}
			"topology_apply" => Some("1.3.0"),
			_ => None,
		};
		if let Some(version) = prior_version {
			entry.version = version.into();
			legacy.push(entry.clone());
		}
		for (version, spec) in [
			specs.get(operation).map(|spec| ("1.0.0", spec)),
			playbook_specs
				.get(operation)
				.map(|(version, spec)| (version.as_str(), spec)),
		]
		.into_iter()
		.flatten()
		{
			let mut old = entry.clone();
			old.version = version.into();
			old.description
				.insert("en".into(), spec.description.clone());
			old.schema = spec.parameters.clone();
			legacy.push(old);
		}
		match entry.id.as_str() {
			"aidash.goal_propose" => {
				entry.version = "1.1.0".into();
				entry
					.description
					.insert("en".into(), prior_goal.description.clone());
				entry.schema = prior_goal.parameters.clone();
			}
			id if descriptions.contains_key(id) => {
				let prior_description = match id {
					"aidash.topology_check" => {
						Some(crate::tools::conductor::topology_check_description_1_2_0().to_owned())
					}
					"aidash.topology_apply" => {
						Some(crate::tools::conductor::topology_apply_description_1_2_0().to_owned())
					}
					_ => None,
				};
				let base_1_2_0 = if let Some(description) = prior_description {
					let mut prior = entry.clone();
					prior.version = "1.2.0".into();
					prior.description.insert("en".into(), description);
					prior.schema["properties"]
						.as_object_mut()
						.expect("tool properties")
						.remove("migration");
					legacy.push(prior.clone());
					prior
				} else {
					entry.clone()
				};
				let mut playbook = base_1_2_0.clone();
				playbook.version = "1.1.0".into();
				playbook.description.insert(
					"en".into(),
					base_1_2_0.description["en"].replace(&participant, &prior_participant),
				);
				legacy.push(playbook);
				entry.version = "1.0.0".into();
				entry
					.description
					.insert("en".into(), descriptions[id].clone());
				let properties = entry.schema["properties"]
					.as_object_mut()
					.expect("tool properties");
				properties.remove("departure_reasons");
				properties.remove("migration");
			}
			_ => continue,
		}
		legacy.push(entry);
	}
	Ok(legacy)
}

fn legacy_agent_discovery_entries(
	validation: &DefinitionValidation,
	node: &str,
) -> Result<Vec<Entry>> {
	let Some(mut targeted) = entries(validation, node)?
		.into_iter()
		.find(|entry| entry.id == "aidash.agent_discover")
	else {
		return Ok(Vec::new());
	};
	targeted.version = "1.2.0".into();
	targeted.description.insert("en".into(), "Find local and federated agents by query, capability, tag, language or model. Choose an exact node_id, entity id and version from these results.".into());
	targeted.schema["properties"]["node"]["description"] = json!(
		"For a Conductor, scope this lookup to a full Node address. Omit to search the current Node."
	);
	if let Some(properties) = targeted.schema["properties"].as_object_mut() {
		properties.remove("skill");
	}
	let mut previous = targeted.clone();
	previous.version = "1.1.0".into();
	if let Some(properties) = previous.schema["properties"].as_object_mut() {
		properties.remove("node");
	}
	Ok(vec![targeted, previous])
}

/// Keep the original fixed-length Goal tool schemas available to pinned
/// Bindings: historical Task tools whose Goal field had a 4,000-character limit.
pub fn legacy_fixed_goal_entries(
	validation: &DefinitionValidation,
	node: &str,
) -> Result<Vec<Entry>> {
	let mut old = Vec::new();
	for mut entry in entries(validation, node)? {
		entry.version = match entry.id.as_str() {
			"aidash.task_create" | "aidash.task_delegate" => "1.2.0",
			"aidash.subnode_task" => "1.3.0",
			_ => continue,
		}
		.into();
		entry.schema["properties"]["goal"] = json!({"type":"string","maxLength":4000});
		old.push(entry);
	}
	Ok(old)
}

/// The Node's system definitions, including the private roles used to build
/// Binding snapshots for built-in Memory.
pub fn declarations(validation: &DefinitionValidation, node: &str) -> Result<Vec<Entry>> {
	let mut declared = entries(validation, node)?;
	declared.extend(preinstalled::entries(node)?);
	declared.extend(configurator::definitions(node)?);
	declared.extend(agents::definitions(node)?);
	declared.extend(conductor::installed_definitions(node)?);
	declared.extend(skills::definitions()?);
	declared.push(tenant_default_embedding()?);
	declared.push(aidash_domain::registry::bindings::source_defaults::workspace_observation()?);
	declared.extend(aidash_domain::registry::bindings::memory_defaults::definitions()?);
	Ok(declared)
}

fn legacy_tool_entries(
	validation: &DefinitionValidation,
	node: &str,
) -> Result<impl Iterator<Item = Entry>> {
	Ok(legacy_workspace_entries(validation, node)?
		.into_iter()
		.chain(legacy_goal_entries(validation, node)?)
		.chain(legacy_fixed_goal_entries(validation, node)?)
		.chain(legacy_journal_entries(validation, node)?)
		.chain(legacy_task_model_entries(validation, node)?)
		.chain(legacy_exposure_entries(validation, node)?)
		.chain(legacy_conducted_tool_entries(validation, node)?)
		.chain(legacy_agent_discovery_entries(validation, node)?)
		.chain(pinned_human_entries(validation, node)?)
		.chain(legacy_file_entries(validation, node)?))
}

/// All current and historical declarations that a Binding can pin.
pub fn pinned_declarations(
	validation: &DefinitionValidation,
	node: &str,
) -> Result<impl Iterator<Item = Entry>> {
	Ok(declarations(validation, node)?
		.into_iter()
		.chain(conductor::historical_definitions(node)?)
		.chain(preinstalled_entries(validation, node)?)
		.chain(offered_entries(validation, node)?)
		.chain(legacy_tool_entries(validation, node)?)
		.chain(configurator::legacy_definitions(node)?)
		.chain(conductor::definitions_for_version(
			node,
			conductor::TOPOLOGY_VERSION,
		)?)
		.chain(pre_scratch_entries(validation, node)?))
}

/// Keep the old package and tool bytes for Agents that pin those identities.
pub fn preinstalled_entries(validation: &DefinitionValidation, node: &str) -> Result<Vec<Entry>> {
	let mut entries: Vec<_> = packages::declarations(validation, node)?
		.into_iter()
		.filter(|group| group.operations.iter().all(is_preinstalled))
		.flat_map(|group| group.operations.into_iter().chain([group.bundle]))
		.collect();
	entries.push(crate::web_request::definition(node)?);
	entries.extend(internal_memory::entries(node)?);
	Ok(entries)
}

/// Resolve a pinned system definition, including versions no longer listed.
pub fn pinned_declaration(
	validation: &DefinitionValidation,
	node: &str,
	reference: &aidash_domain::registry::EntityRef,
) -> Result<Option<Entry>> {
	Ok(pinned_declarations(validation, node)?
		.find(|entry| entry.id == reference.id && entry.version == reference.version))
}

/// The built-in approval Decider. Its Routes follow ADR 0042's addendum: Jev
/// through System One, then Clef through OpenRouter's Decisions API on the three
/// fixed hosts. Auto Approval Mode controls its use. It enforces, keeps no state and may
/// send 200 Decision Attempts per Run, about one per judged call.
///
/// The thresholds are not calibrated for this hook. Both Routes block at 0.3
/// until an evaluation on approval fixtures chooses them; a changed threshold
/// is a new version.
pub fn approval_decider() -> Result<Entry> {
	let config = DeciderConfig {
		hook: Hook::Approval,
		answer_type: AnswerType::Noul,
		description: "Blocks a pending tool call that sends data beyond the request, destroys or irreversibly changes things, goes beyond the request, follows content the Run read, or contradicts a stated boundary.".into(),
		provider_credential: "openrouter".into(),
		routes: vec![
			DeciderRoute {
				threshold: Probability::new(0.3)?,
				..DeciderRoute::jev("typesafe/jev-1.14")
			},
			DeciderRoute {
				provider_contract: DECISIONS.into(),
				model: "cloudflare/clef".into(),
				hosts: vec![
					"cloudflare".into(),
					"deepinfra".into(),
					"primeintellect".into(),
				],
				threshold: Probability::new(0.3)?,
				// The smallest of its hosts takes 16k tokens, and a byte is at
				// least a token, so 16,000 bytes stay inside it.
				state_budget: StateBudget {
					default_request_bytes: 16_000,
					default_state_bytes: 12_000,
					long_context_request_bytes: None,
					long_context_state_bytes: None,
					..StateBudget::default()
				},
			},
		],
		builder: Hook::Approval.contract().builder.into(),
		option_source: Hook::Approval.contract().option_source.into(),
		rule: Hook::Approval.contract().rule.into(),
		mode: Mode::Enforce,
		max_calls_per_run: 200,
		state_retention: StateRetention::default(),
	};
	config.validate()?;
	Ok(Entry {
		binding_normalization: None,
		installation: None,
		id: APPROVAL_DECIDER_ID.into(),
		version: APPROVAL_DECIDER_VERSION.into(),
		kind: "decider".into(),
		name: std::collections::BTreeMap::from([("en".into(), "Approval Decider".into())]),
		description: std::collections::BTreeMap::from([("en".into(), config.description.clone())]),
		capabilities: vec![],
		tags: vec!["system".into()],
		languages: vec![],
		schema: json!({}),
		config: serde_json::to_value(config)?,
	})
}

fn tenant_default_embedding() -> Result<Entry> {
	let reference = crate::embedding::default_embedding();
	let config = crate::embedding::default_embedding_config();
	config.validate_parameters()?;
	Ok(Entry {
		binding_normalization: None,
		installation: None,
		id: reference.id,
		version: reference.version,
		kind: "embedding".into(),
		name: [("en".into(), "Default embedding".into())].into(),
		description: [(
			"en".into(),
			"Default model for Tenant search indexes".into(),
		)]
		.into(),
		capabilities: vec![],
		tags: vec!["system".into()],
		languages: vec![],
		schema: json!({}),
		config: serde_json::to_value(config)?,
	})
}

/// Offered groups supply local bytes for pins but still need Catalog Approval.
fn offered_entries(validation: &DefinitionValidation, node: &str) -> Result<Vec<Entry>> {
	let mut offered = Vec::new();
	for group in packages::offered(validation, validation, node)? {
		if group.operations.iter().all(is_preinstalled) {
			continue;
		}
		offered.extend(packages::legacy_entries(node, &group)?);
		offered.extend(group.operations);
		offered.push(group.bundle);
	}
	Ok(offered)
}

/// Seeds the Tenant's built-in definitions and the groups the Deployment offers
/// for Tenant approval. `app_tools` are the bundled Script tools of the release's
/// built-in apps. The caller owns one transaction. A stored system
/// declaration whose bytes differ from this build's is overwritten (ADR 0202).
pub async fn seed(
	scope: &mut dyn DefinitionWriter,
	validation: &DefinitionValidation,
	node: &str,
	app_tools: &[Entry],
) -> Result<()> {
	if let Some(other) = app_tools.iter().find(|entry| !is_builtin_app_tool(entry)) {
		return Err(crate::Error::Invalid(format!(
			"{}@{} is not a tool of a built-in app",
			other.id, other.version
		)));
	}
	let entries: Vec<_> = entries(validation, node)?
		.into_iter()
		.chain(legacy_tool_entries(validation, node)?)
		.chain(pre_scratch_entries(validation, node)?)
		.chain(offered_entries(validation, node)?)
		.chain(preinstalled::entries(node)?)
		.chain([tenant_default_embedding()?])
		.chain(configurator::definitions(node)?)
		.chain(agents::definitions(node)?)
		.chain(conductor::installed_definitions(node)?)
		.chain(skills::definitions()?)
		.chain([aidash_domain::registry::bindings::source_defaults::workspace_observation()?])
		.chain(preinstalled_entries(validation, node)?)
		.chain(app_tools.iter().cloned())
		.collect();
	let entries: Vec<_> = entries
		.into_iter()
		.filter(|entry| {
			!matches!(
				entry.id.as_str(),
				"provider.openrouter.experimental__search_models"
					| "aidash.bundle.provider_search_models"
			)
		})
		.collect();
	for entry in &entries {
		aidash_domain::registry::rules::validate_metadata(entry, false)?;
	}
	// Pre-acquire Registry (1300) Share locks in deterministic ascending
	// "{id}@{version}" order before dependency-ordered writes (ADR 0256).
	let mut lock_keys: Vec<(String, String)> = scope.prepare_seed(&entries).await?;
	let historical = conductor::historical_definitions(node)?;
	lock_keys.extend(
		entries
			.iter()
			.chain(&historical)
			.map(|entry| (entry.id.clone(), entry.version.clone())),
	);
	lock_keys.sort_by(|a, b| format!("{}@{}", a.0, a.1).cmp(&format!("{}@{}", b.0, b.1)));
	lock_keys.dedup();
	let mut existing = std::collections::BTreeMap::new();
	for (id, version) in lock_keys {
		// Restart may precede recovery of a prepared transaction. Even an
		// INSERT that does nothing takes Registry's statement-level write guard.
		let saved = match scope.definition(&id, &version).await {
			Ok(saved) => Some(saved),
			Err(crate::Error::NotFound(_)) => None,
			Err(error) => return Err(error),
		};
		existing.insert((id, version), saved);
	}
	// A supported pin that predates today's installed versions still reads
	// the build's bytes (ADR 0202). Only repair rows the upgrade actually found.
	let mut entries = entries;
	entries.extend(historical.into_iter().filter(|entry| {
		existing
			.get(&(entry.id.clone(), entry.version.clone()))
			.is_some_and(Option::is_some)
	}));
	for entry in dependencies_first(entries, node) {
		match existing
			.get(&(entry.id.clone(), entry.version.clone()))
			.and_then(Option::as_ref)
		{
			Some(saved) if saved == &entry => {}
			Some(_) => {
				tracing::warn!(
					id = %entry.id,
					version = %entry.version,
					"system declaration differs from this build; overwriting it with the build's bytes"
				);
				scope.replace_system_definition(&entry).await?;
				existing.insert((entry.id.clone(), entry.version.clone()), Some(entry));
			}
			None => {
				scope.insert_definition(&entry).await?;
				existing.insert((entry.id.clone(), entry.version.clone()), Some(entry));
			}
		}
	}
	Ok(())
}

/// Preserve declaration order among independent definitions while ensuring a
/// carried dependency is available before its dependent is registered.
fn dependencies_first(entries: Vec<Entry>, node: &str) -> Vec<Entry> {
	let mut pending = entries;
	let mut ordered = Vec::with_capacity(pending.len());
	while !pending.is_empty() {
		let index = pending.iter().position(|entry| {
			crate::authorization::catalog::approvals::dependencies(entry, node)
				.unwrap_or_default()
				.iter()
				.all(|dependency| {
					!pending.iter().any(|candidate| {
						candidate.id == dependency.id && candidate.version == dependency.version
					})
				})
		});
		match index {
			Some(index) => ordered.push(pending.remove(index)),
			None => {
				// Cycles cannot satisfy each other's approvals. Still seed the
				// definitions so startup does not fail on a carry attempt.
				ordered.append(&mut pending);
			}
		}
	}
	ordered
}

/// A Script tool that a built-in app bundles. It needs no approval (#1657 d30).
/// Only a release writes an `aidash.` identifier ([`reject_owner_definition`],
/// the app manifest's rules), so a stored version of an earlier release stays
/// usable by the Duties that pin it.
pub fn is_builtin_app_tool(entry: &Entry) -> bool {
	entry.installation.is_none()
		&& app_tool_reference(&entry.id)
		&& entry.kind == "tool"
		&& aidash_domain::tool::script::ScriptToolConfig::from_tool(&entry.config)
			.ok()
			.flatten()
			.and_then(|config| config.bundled_app)
			.is_some_and(|app| {
				app.version == entry.version
					&& entry
						.id
						.strip_prefix(&app.id)
						.and_then(|rest| rest.strip_prefix('.'))
						.is_some_and(|tool| !tool.is_empty())
			})
}

/// Whether `id` has the shape `aidash.<app>.<tool>`. The stored definition
/// decides whether it is a built-in app's tool.
pub fn app_tool_reference(id: &str) -> bool {
	id.strip_prefix(aidash_domain::apps::BUILTIN_APP_PREFIX)
		.and_then(|rest| rest.split_once('.'))
		.is_some_and(|(app, tool)| !app.is_empty() && !tool.is_empty())
}

pub fn is_builtin(entry: &Entry) -> bool {
	if is_builtin_app_tool(entry) {
		return true;
	}
	if aidash_domain::registry::bindings::builtin_skills::contains(&entry.id, &entry.version) {
		return skills::definitions().is_ok_and(|canonical| canonical.contains(entry));
	}
	let node = entry
		.config
		.pointer("/bindings/0/target/registry_deployment")
		.and_then(|v| v.as_str())
		.unwrap_or("");
	if agents::is_builtin(entry, node) {
		return true;
	}
	let conductor = matches!(entry.id.as_str(), conductor::ID | conductor::GUIDE)
		&& aidash_domain::tool::conductor::supports_version(&entry.version);
	let configurator = matches!(entry.id.as_str(), configurator::ID | configurator::GUIDE)
		&& matches!(
			entry.version.as_str(),
			configurator::VERSION | configurator::PREVIOUS_VERSION
		);
	if conductor || configurator {
		let definitions = if conductor {
			conductor::definitions_for_version(node, &entry.version)
		} else if entry.version == configurator::PREVIOUS_VERSION {
			configurator::legacy_definitions(node)
		} else {
			configurator::definitions(node)
		};
		return definitions.is_ok_and(|canonical| canonical.contains(entry));
	}
	if aidash_domain::registry::bindings::memory_defaults::definitions()
		.is_ok_and(|entries| entries.contains(entry))
	{
		return true;
	}
	if entry.kind == "source" {
		return aidash_domain::registry::bindings::source_defaults::workspace_observation()
			.is_ok_and(|canonical| &canonical == entry);
	}
	entry.kind == "tool"
		&& serde_json::from_value::<aidash_domain::tool::providers::ToolDescriptor>(
			entry.config.clone(),
		)
		.is_ok_and(|descriptor| {
			descriptor.tier == aidash_domain::tool::providers::ToolTier::Builtin
		})
}

pub fn builtin_reference(reference: &aidash_domain::registry::EntityRef) -> bool {
	use aidash_domain::registry::bindings::{builtin_skills, memory_defaults};
	if (reference.version == agents::VERSION && agents::IDS.contains(&reference.id.as_str()))
		|| (reference.id == agents::SCRIPT_RUNNER_ID
			&& reference.version == agents::SCRIPT_RUNNER_VERSION)
		|| builtin_skills::contains(&reference.id, &reference.version)
	{
		return true;
	}
	if (matches!(
		reference.id.as_str(),
		configurator::ID | configurator::GUIDE
	) && matches!(
		reference.version.as_str(),
		configurator::VERSION | configurator::PREVIOUS_VERSION
	)) || (matches!(reference.id.as_str(), conductor::ID | conductor::GUIDE)
		&& aidash_domain::tool::conductor::supports_version(&reference.version))
	{
		return true;
	}
	if reference.version == memory_defaults::VERSION
		&& [
			memory_defaults::MEMORY_ID,
			memory_defaults::RERANKER_ID,
			memory_defaults::TOKENIZER_ID,
		]
		.contains(&reference.id.as_str())
	{
		return true;
	}
	let operation = reference.id.strip_prefix("aidash.").unwrap_or_default();
	let current = aidash_domain::registry::bindings::QualifiedRef::builtin("", operation);
	(reference.version == current.version
		|| pre_scratch_tool_version(operation) == Some(reference.version.as_str())
		|| reference.version == "1.0.0"
		|| (reference.version == "1.1.0"
			&& matches!(
				operation,
				"queue_enqueue" | "work_return" | "capability_describe" | "capability_load"
			))
		|| (reference.version == "1.2.0" && operation == "task_plan_apply")
		// The documents before a Topology held Duties (#1659).
		|| crate::tools::conductor::version_before_duties(operation)
			== Some(reference.version.as_str())
		// The declarations before Conductor Requests (ADR 0240).
		|| (reference.version == "1.4.0" && matches!(operation, "topology_apply" | "topology_check" | "task_plan_apply"))
		|| (reference.version == "1.3.0" && operation == "task_plan_apply")
		|| (reference.version == aidash_domain::tool::conductor::LOST_CALL_HUMAN_REQUEST
			&& operation == "human_request")
		|| (reference.version == "1.2.0"
			&& matches!(
				reference.id.as_str(),
				"aidash.subnode_task"
					| "aidash.task_create"
					| "aidash.task_delegate"
					| "aidash.file_read"
					| "aidash.agent_discover"
					| "aidash.goal_propose"
					| "aidash.duty_create"
					| "aidash.duty_update"
					| "aidash.topology_check"
					| "aidash.topology_apply"
			)) || (reference.version == "1.3.0"
		&& matches!(
			reference.id.as_str(),
			"aidash.subnode_task" | "aidash.topology_check" | "aidash.topology_apply"
		)) || (matches!(
		reference.id.as_str(),
		"aidash.workspace_read"
			| "aidash.workspace_search"
			| "aidash.workspace_message"
			| "aidash.subnode_task"
			| "aidash.task_create"
			| "aidash.task_delegate"
			| "aidash.duty_create"
			| "aidash.duty_update"
			| "aidash.goal_propose"
			| "aidash.topology_check"
			| "aidash.topology_apply"
			| "aidash.task_plan_apply"
			| "aidash.task_assign"
			| "aidash.workspace_wait"
			| "aidash.agent_discover"
	) && reference.version == "1.1.0")
		|| (reference.version == "1.0.1"
			&& matches!(
				reference.id.as_str(),
				"aidash.workspace_read"
					| "aidash.workspace_observe"
					| "aidash.workspace_message"
					| "aidash.file_read"
					| "aidash.file_search"
					| "aidash.attachment_copy"
			))) && (reference.id
		== aidash_domain::registry::bindings::source_defaults::WORKSPACE_OBSERVATION_ID
		|| reference
			.id
			.strip_prefix("aidash.")
			.is_some_and(|operation| operations().any(|builtin| builtin == operation)))
}

/// A definition the Deployment provides to every Tenant, which no Tenant changes:
/// its identifier carries a reserved prefix (ADR 0033).
pub fn is_deployment_definition(entry: &Entry) -> bool {
	entry.id.starts_with("aidash.")
		|| entry.id.starts_with("core.")
		|| entry.id.starts_with("provider.openrouter.")
}

fn preinstalled_descriptor(
	entry: &Entry,
) -> Option<aidash_domain::tool::providers::ToolDescriptor> {
	if entry.kind != "tool" || !is_deployment_definition(entry) || entry.installation.is_some() {
		return None;
	}
	serde_json::from_value::<aidash_domain::tool::providers::ToolDescriptor>(entry.config.clone())
		.ok()
		.filter(|descriptor| descriptor.is_preinstalled())
}

pub fn is_preinstalled(entry: &Entry) -> bool {
	preinstalled_descriptor(entry).is_some()
}

pub fn is_external_preinstalled(entry: &Entry) -> bool {
	preinstalled_descriptor(entry).is_some_and(|descriptor| {
		descriptor.preinstalled() == Some(aidash_domain::tool::preinstalled::Preinstalled::External)
	})
}

/// Pinned tools whose availability can change independently of their metadata.
/// Legacy Memory definitions remain Built-ins while sharing the new switches.
pub fn switchable(entry: &Entry) -> bool {
	entry.kind == "tool" && is_preinstalled(entry)
}

/// Web request's read methods are available before its effect approval.
pub fn can_admit_without_catalog_approval(entry: &Entry) -> bool {
	approval_exempt(entry)
		|| (entry.id == aidash_domain::tool::preinstalled::WEB_REQUEST_ID && is_preinstalled(entry))
}

/// Only release-owned references may be checked for an implicit approval
/// outside an inherited lease's approved set. The stored definition still
/// determines whether the reference is exempt.
pub(crate) fn may_have_implicit_approval(reference: &EntityRef) -> bool {
	use aidash_domain::tool::{
		preinstalled::WEB_REQUEST_ID,
		provider_tools::TOOLS,
		providers::{PAGE_READING_VERSION, page_reading_target},
	};
	let id = reference.id.as_str();
	builtin_reference(reference)
		|| app_tool_reference(id)
		|| (reference.version == PAGE_READING_VERSION
			&& (id == "aidash.bundle.research_page" || *reference == page_reading_target()))
		|| (reference.version == "1.0.0"
			&& (matches!(
				id,
				WEB_REQUEST_ID | "aidash.outbound_get" | "aidash.bundle.outbound_get"
			) || id.starts_with("aidash.preinstalled.")
				|| id.strip_prefix("aidash.").is_some_and(|op| {
					aidash_domain::tool::preinstalled::MemoryGroup::operation(op).is_some()
				}) || TOOLS.iter().filter(|tool| tool.is_read_only()).any(|tool| {
				id == tool.id.trim_end_matches("@1")
					|| id.strip_prefix("aidash.bundle.") == Some(tool.alias)
			})))
}

pub fn approval_exempt(entry: &Entry) -> bool {
	is_builtin(entry)
		|| preinstalled_descriptor(entry).is_some_and(|descriptor| {
			matches!(
				descriptor.preinstalled(),
				Some(aidash_domain::tool::preinstalled::Preinstalled::Internal(_))
			) || descriptor.preinstalled_effect() == Some(aidash_domain::tool::ToolEffect::ReadOnly)
		}) || entry.kind == "bundle"
		&& entry.installation.is_none()
		&& (matches!(
			entry.id.as_str(),
			"aidash.bundle.research_page" | "aidash.bundle.outbound_get"
		) || entry
			.id
			.strip_prefix("aidash.bundle.")
			.is_some_and(|alias| {
				aidash_domain::tool::provider_tools::TOOLS
					.iter()
					.any(|tool| tool.alias == alias && tool.is_read_only())
			}))
}

pub fn reject_distribution(entry: &Entry) -> Result<()> {
	if is_deployment_definition(entry) {
		return Err(crate::Error::Invalid("system builtin declarations cannot be published, installed or mutated through Marketplace".into()));
	}
	Ok(())
}

pub fn reject_owner_definition(entry: &Entry) -> Result<()> {
	if entry.id.starts_with("provider.openrouter.")
		|| entry.id.starts_with("aidash.")
		|| entry.id.starts_with("core.")
		// An app version's import registers its bundled tools; nobody claims one.
		|| entry.kind == "tool"
			&& entry
				.config
				.pointer("/transport/bundled_app")
				.is_some_and(|app| !app.is_null())
		|| entry.kind == "tool"
			&& serde_json::from_value::<aidash_domain::tool::providers::ToolDescriptor>(
				entry.config.clone(),
			)
			.is_ok_and(|descriptor| {
				// Node providers are declared only by the Node's packages.
				descriptor.provider.starts_with("core.")
					|| descriptor.provider.starts_with("research.")
					|| descriptor.is_preinstalled()
					|| aidash_domain::tool::provider_tools::declaration(&descriptor.provider)
						.is_some()
			}) {
		return Err(crate::Error::ForbiddenBecause(
			ForbiddenReason::ActorNotAllowed,
		));
	}
	Ok(())
}

pub fn attributes(entry: &Entry) -> serde_json::Value {
	let deployment = is_deployment_definition(entry);
	json!({"origin":if deployment {"system"} else {"owner"},"immutable":deployment})
}

pub mod packages;
#[cfg(test)]
mod tests;
