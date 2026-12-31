//! The Plugins that a session writes.
//!
//! A draft has no row of its own. It is what the calls of [`WRITE`] in the session add up to, so
//! the conversation holds all there is to it and takes it along when it goes. The Registry gets a
//! copy only once the draft has passed its test.
use super::{
	Configurator, ConfiguratorDiff, ConfiguratorRepository, ConfiguratorToolCall, TargetKind,
	ToolStatus, administrator, tools::Effect,
};
use crate::{
	Error, OutsideTx, Result,
	plugins::{Caller, PluginRepository},
	ports::{TenantRepository, WorkspaceRepository},
};
use aidash_domain::{
	PluginSource, TenantAccess, TenantId,
	agent_plugin::{self, MCP_SCHEMA, PLUGIN_SCHEMA, PluginFile, PluginName, Rejection},
	ids::{IdentityId, PluginId},
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

/// The tool whose calls make a draft.
pub(super) const WRITE: &str = "plugin_files_write";
const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_DRAFT_BYTES: usize = 1024 * 1024;

/// What an engine has to know to write a package that loads and a server that answers.
pub(super) fn guide() -> String {
	format!(
		"\
You can write an Agent Plugin yourself: a package of Skills and MCP servers. An MCP server exists \
only as a part of a Plugin. Write the files with `{WRITE}`, then give the `source` that it answers \
to `plugin_register_and_test`. Read the report, repair the files and test again until they pass. \
Only then is the Plugin in the Registry. A call of a tool has to be a part of the test.

- `plugin.json`: {{\"$schema\": \"{PLUGIN_SCHEMA}\", \"name\": the name of the draft, \"version\": \
\"1.0.0\", \"description\": what it is for}}
- `skills/NAME/SKILL.md`: a line `---`, the lines `name: NAME` and `description: ` with when to use \
it, a line `---`, then the instructions.
- `mcp.json`: {{\"$schema\": \"{MCP_SCHEMA}\", \"mcpServers\": {{\"NAME\": {{\"type\": \"stdio\", \
\"command\": \"python3\", \"args\": [\"server.py\"]}}}}}}. A server that runs elsewhere is \
{{\"type\": \"streamable-http\", \"url\": \"https://...\"}}.

A `stdio` server runs in a sandbox, with `python3` (3.13) or `node` (22) and their standard \
libraries. Nothing can be installed. So write the protocol yourself: JSON-RPC 2.0 with one message \
in each line of standard input and standard output, flushed at once, and nothing else on standard \
output. Answer `initialize` with {{\"protocolVersion\": \"2025-06-18\", \"capabilities\": \
{{\"tools\": {{}}}}, \"serverInfo\": {{\"name\": ..., \"version\": ...}}}}, `tools/list` with \
{{\"tools\": [{{\"name\": ..., \"description\": ..., \"inputSchema\": {{\"type\": \"object\", ...}}}}]}} \
and `tools/call` with {{\"content\": [{{\"type\": \"text\", \"text\": ...}}]}}. A message without an \
`id` gets no answer. A tool that fails answers the reason as `content` beside \"isError\": true: the \
report shows it.

No file may hold a Secret. A server that needs one has to run elsewhere, and the person connects it \
in the app."
	)
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DraftChange {
	/// The name of the Plugin: small letters, digits, `.` and `-`. All calls of this name in the
	/// conversation write the same draft.
	plugin: PluginName,
	/// Begin again with the files of this Plugin of the Registry, to change it. What the draft had
	/// is gone.
	#[serde(default)]
	start_from: Option<PluginId>,
	/// Files to add, or to put in the place of those that are there. The others stay.
	#[serde(default)]
	files: Vec<DraftFile>,
	/// Paths of files to take out.
	#[serde(default)]
	remove: BTreeSet<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct DraftFile {
	/// Its place in the Plugin, such as `plugin.json` or `skills/tone/SKILL.md`.
	path: String,
	/// All of it.
	text: String,
}

impl DraftChange {
	fn of(call: &ConfiguratorToolCall) -> Option<Self> {
		serde_json::from_value(Value::Object(call.arguments.clone())).ok()
	}
}

#[derive(Debug, Default)]
struct Draft {
	base: Option<PluginId>,
	files: BTreeMap<String, String>,
	removed: BTreeSet<String>,
}

impl Draft {
	/// What `calls` made of `plugin`.
	fn replay(calls: &[ConfiguratorToolCall], plugin: &PluginName) -> Self {
		let mut draft = Self::default();
		calls
			.iter()
			.filter_map(DraftChange::of)
			.filter(|change| change.plugin == *plugin)
			.for_each(|change| draft.take(change));
		draft
	}

	/// The draft as it was when a call answered `digest`.
	fn at(calls: &[ConfiguratorToolCall], digest: &str) -> Option<Self> {
		let last = calls
			.iter()
			.rposition(|call| call.result["source"]["digest"] == digest)?;
		let plugin = DraftChange::of(&calls[last])?.plugin;
		Some(Self::replay(&calls[..=last], &plugin))
	}

	fn take(&mut self, change: DraftChange) {
		if change.start_from.is_some() {
			*self = Self {
				base: change.start_from,
				..Self::default()
			};
		}
		for path in change.remove {
			self.files.remove(&path);
			self.removed.insert(path);
		}
		for DraftFile { path, text } in change.files {
			self.removed.remove(&path);
			self.files.insert(path, text);
		}
	}

	fn check_size(&self) -> Result<()> {
		if let Some((path, _)) = self
			.files
			.iter()
			.find(|(_, text)| text.len() > MAX_FILE_BYTES)
		{
			return Err(Error::Invalid(format!(
				"`{path}` is longer than {MAX_FILE_BYTES} bytes."
			)));
		}
		if self.files.values().map(String::len).sum::<usize>() > MAX_DRAFT_BYTES {
			return Err(Error::Invalid(format!(
				"The draft is longer than {MAX_DRAFT_BYTES} bytes."
			)));
		}
		Ok(())
	}

	async fn files(
		&self,
		outside: &mut OutsideTx,
		plugins: &dyn PluginRepository,
		by: TenantAccess,
	) -> Result<Vec<PluginFile>> {
		let mut files = BTreeMap::new();
		if let Some(base) = self.base {
			let by = Caller::Tenant(by);
			let plugin = plugins.get(by, base).await?;
			let kept = plugins.pinned_files(outside, by, &plugin).await?;
			files.extend(kept.into_iter().map(|file| (file.path, file.bytes)));
		}
		files.retain(|path, _| !self.removed.contains(path));
		let written = self.files.iter();
		files.extend(written.map(|(path, text)| (path.clone(), text.clone().into_bytes())));
		Ok(files
			.into_iter()
			.map(|(path, bytes)| PluginFile { path, bytes })
			.collect())
	}
}

/// The files for a person to read, each under its path.
fn shown(files: &[PluginFile]) -> Value {
	let files: Map<_, _> = files
		.iter()
		.map(|file| {
			let text = std::str::from_utf8(&file.bytes)
				.map_or_else(|_| format!("{} bytes", file.bytes.len()), str::to_owned);
			(file.path.clone(), Value::String(text))
		})
		.collect();
	json!({ "files": files })
}

/// What the draft is so far. It has a `source` once it can be tested.
fn told(plugin: &PluginName, files: &[PluginFile]) -> Result<Value> {
	let sizes: Vec<_> = files
		.iter()
		.map(|file| json!({"path": file.path, "size_bytes": file.bytes.len()}))
		.collect();
	let lacks = |problem: String| {
		json!({
			"message": format!("The draft of {plugin} cannot be tested yet."),
			"problem": problem,
			"files": sizes,
		})
	};
	match agent_plugin::load(files) {
		// Nothing repairs a draft with such a file but a call without it.
		Err(refused @ (Rejection::InvalidPath(_) | Rejection::PackageLimit)) => {
			Err(aidash_domain::Error::from(refused).into())
		}
		Err(refused) => Ok(lacks(refused.to_string())),
		Ok(loaded) if loaded.manifest.name != *plugin => Ok(lacks(format!(
			"plugin.json has the name {}, and the draft is {plugin}",
			loaded.manifest.name
		))),
		Ok(loaded) => Ok(json!({
			"message": format!("The draft of {plugin} can be tested."),
			"source": PluginSource::authored(files),
			"skills": loaded.skills.iter().map(|skill| &skill.name).collect::<Vec<_>>(),
			"servers": loaded.servers.keys().collect::<Vec<_>>(),
			"findings": loaded.findings,
			"files": sizes,
		})),
	}
}

impl<R: TenantRepository + WorkspaceRepository + ConfiguratorRepository> Configurator<'_, R> {
	/// Every change of a draft that this session made, in its order.
	async fn written(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		session: Uuid,
	) -> Result<Vec<ConfiguratorToolCall>> {
		self.repository
			.transact_session(outside, tenant, session, |state, conversation, _| {
				administrator(state, person)?;
				Ok(conversation
					.messages
					.iter()
					.flat_map(|entry| &entry.message.tool_calls)
					.filter(|call| call.name == WRITE && call.status == ToolStatus::Succeeded)
					.cloned()
					.collect())
			})
			.await
	}

	pub(super) async fn write_plugin(
		&self,
		outside: &mut OutsideTx,
		tenant: TenantId,
		person: IdentityId,
		session: Uuid,
		change: DraftChange,
	) -> Result<Effect> {
		let by = self.access(outside, tenant, person).await?;
		let calls = self.written(outside, tenant, person, session).await?;
		let plugin = change.plugin.clone();
		let mut draft = Draft::replay(&calls, &plugin);
		let former = draft.files(outside, self.plugins, by).await?;
		draft.take(change);
		draft.check_size()?;
		let files = draft.files(outside, self.plugins, by).await?;
		let result = told(&plugin, &files)?;
		let diff = ConfiguratorDiff::of(
			TargetKind::Plugin,
			None,
			plugin.as_str(),
			(!former.is_empty()).then(|| shown(&former)).as_ref(),
			&shown(&files),
		);
		Ok(Effect {
			result,
			diff: (!diff.fields.is_empty()).then_some(diff),
			card: None,
		})
	}

	/// The files of the draft that a call answered `digest` for.
	pub(super) async fn drafted(
		&self,
		outside: &mut OutsideTx,
		by: TenantAccess,
		session: Uuid,
		digest: &str,
	) -> Result<Vec<PluginFile>> {
		let calls = self
			.written(outside, by.tenant_id(), by.identity_id(), session)
			.await?;
		let draft = Draft::at(&calls, digest).ok_or_else(|| {
			Error::Invalid(format!(
				"No draft of this conversation has that digest. `{WRITE}` answers the right source."
			))
		})?;
		let files = draft.files(outside, self.plugins, by).await?;
		if agent_plugin::tree_digest(&files) != digest {
			return Err(Error::Conflict("The draft was changed.".into()));
		}
		Ok(files)
	}
}
