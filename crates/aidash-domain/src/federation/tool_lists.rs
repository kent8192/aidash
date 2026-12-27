//! Federation Tool Request, Federation Tool Allowance and Federation Tool Block (ADR 0139).
//!
//! A Run that a Remote Grant started may use a listable tool only when both the Home's
//! Request and the receiving Node's Allowance name it, and the receiver's Block does not.
//! A tool that either side lacks is not refused outright: the Run stops and asks that side.
use crate::tool::ToolConfig;
use crate::tool::contract::{ToolContract, ToolIdentity, ToolReach, builtin_reach};
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Most patterns one list may hold.
pub const MAX_PATTERNS: usize = 256;
/// Longest pattern, in bytes.
pub const MAX_PATTERN_BYTES: usize = 200;
/// The `type` of the RFC 9396 `authorization_details` entry a Remote Grant carries.
pub const AUTHORIZATION_DETAIL_TYPE: &str = "aidash.federation.tools";

/// The key a `thread_message` call that sends files is listed under. A message with files
/// moves the Run's files to the Home, which a plain message does not, so the lists name it apart
/// and the defaults leave it out (decision 6). `thread_message*` names both.
pub const THREAD_MESSAGE_FILES: &str = "thread_message:files";

/// The tools a new Node Registration starts with on both sides: those acting only on the
/// Home's own Threads and people, plus the receiving Agent's Skills. `thread_message` is
/// a message without files; with files it is [`THREAD_MESSAGE_FILES`].
pub const DEFAULT_TOOLS: &[&str] = &[
	"task_create",
	"deliverable_note",
	"thread_message",
	"thread_read",
	"thread_observe",
	"memory_list",
	"memory_grep",
	"memory_read",
	"memory_amend",
	"human_request",
	"skill_list",
	"skill_load",
	"skill_read",
	"skill_asset_read",
];

/// What a call to a tool that is blocked, Reach never, or unknown to this Node answers a remote
/// Run, the same words for all three so the answer reveals nothing about which it was.
pub const UNAVAILABLE_TOOL: &str = "this tool is not available on this Node";

/// The key the lists know a builtin `key` by: a Workspace tool a saved Agent pins is listed
/// under the Thread tool that replaces it (#1008), and so is the key of its message's files.
/// Any other key is unchanged.
pub fn current_key(key: &str) -> &str {
	match key {
		"workspace_message:files" => THREAD_MESSAGE_FILES,
		key => crate::tool::thread_tools::current(key),
	}
}

/// The key a list written before #1008 named the same tool by, if `key` (a [`current_key`])
/// has one.
fn former_key(key: &str) -> Option<&'static str> {
	match key {
		THREAD_MESSAGE_FILES => Some("workspace_message:files"),
		key => crate::tool::thread_tools::former(key),
	}
}

/// The key a list matches for a Registry tool.
pub fn registry_key(definition: &str, tool: &str) -> String {
	format!("registry:{definition}/{tool}")
}

/// The operation a Registry tool definition is listed under: the MCP server's own tool name, the
/// native operation, or `invoke` for the one operation of an HTTP or Agent tool.
pub fn registry_operation(config: &ToolConfig) -> &str {
	match config {
		ToolConfig::Mcp { tool_name, .. } => tool_name,
		ToolConfig::Native { operation, .. } => operation,
		ToolConfig::Http { .. } | ToolConfig::Agent { .. } | ToolConfig::Script { .. } => "invoke",
	}
}

/// The key the Federation tool lists match for `contract`. A builtin, and a core provider's
/// descriptor, is its builtin name ([`current_key`]: a pinned Workspace tool is its Thread
/// tool); a Registry tool or a descriptor of another provider is
/// `registry:<definition id>/<operation>`, which names the definition and operation but not
/// the version, so a list outlives a new version. `operation` is the descriptor's operation or
/// [`registry_operation`]; it is ignored for a builtin.
pub fn list_key(contract: &ToolContract, operation: &str) -> String {
	match &contract.identity {
		ToolIdentity::Builtin(name) => {
			current_key(name.strip_prefix("builtin:").unwrap_or(name)).to_owned()
		}
		ToolIdentity::Registry(reference) => registry_key(&reference.id, operation),
		ToolIdentity::Descriptor(_) if builtin_reach(operation).is_some() => {
			current_key(operation).to_owned()
		}
		ToolIdentity::Descriptor(reference) => registry_key(&reference.id, operation),
		// Never reaches a remote Run, so no list names it.
		ToolIdentity::AgentPlugin(tool) => {
			format!("agent-plugin:{}/{}/{}", tool.plugin, tool.server, tool.tool)
		}
	}
}

/// The keys the lists must all let through, in order, for one call of a tool listed under `key`.
/// A `thread_message` (or the pinned `workspace_message`) whose `files` is anything but absent,
/// null or empty also needs [`THREAD_MESSAGE_FILES`], after the plain key, so a message with
/// files is never more permitted than one without and a call the tool would refuse never passes
/// as a plain message. Every other call needs `key` alone. Keys are [`current_key`]s.
pub fn call_keys(key: String, arguments: &serde_json::Value) -> Vec<String> {
	let key = current_key(&key).to_owned();
	let files = key == "thread_message"
		&& match arguments.get("files") {
			None | Some(serde_json::Value::Null) => false,
			Some(serde_json::Value::Array(files)) => !files.is_empty(),
			Some(_) => true,
		};
	if files {
		vec![key, THREAD_MESSAGE_FILES.to_owned()]
	} else {
		vec![key]
	}
}

/// The key a Registry definition `id` is listed under, read from its `config` the way [`list_key`]
/// reads a contract: a core provider's descriptor is its builtin name, any other descriptor or
/// a tool transport `registry:<id>/<operation>`. `None` when `config` is neither.
pub fn definition_key(id: &str, config: &serde_json::Value) -> Option<String> {
	if config.get("provider").is_some() {
		let descriptor: crate::tool::providers::ToolDescriptor =
			serde_json::from_value(config.clone()).ok()?;
		return Some(if builtin_reach(&descriptor.operation).is_some() {
			current_key(&descriptor.operation).to_owned()
		} else {
			registry_key(id, &descriptor.operation)
		});
	}
	let config: ToolConfig = serde_json::from_value(config.clone()).ok()?;
	Some(registry_key(id, registry_operation(&config)))
}

/// One tool a receiving Node offers a peer for its Request, as `scoped/tools/discover` lists it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct DiscoveredTool {
	pub key: String,
	pub reach: ToolReach,
}

/// The answer of `scoped/tools/discover`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ToolDiscovery {
	pub tools: Vec<DiscoveredTool>,
}

/// One tool name or `*` pattern, such as `file_*` or `registry:github/*`. Matching is
/// case-sensitive: an MCP server's tool name keeps its case in the key (`registry:weather/getWeather`).
#[derive(
	Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct ToolPattern(String);

impl ToolPattern {
	pub fn new(pattern: impl Into<String>) -> Result<Self> {
		let pattern = pattern.into();
		let valid = |c: char| {
			c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':' | '/' | '@' | '*')
		};
		if pattern.is_empty() || pattern.len() > MAX_PATTERN_BYTES || !pattern.chars().all(valid) {
			return Err(Error::Invalid(format!(
				"tool pattern must be 1 to {MAX_PATTERN_BYTES} letters, digits or _-.:/@*"
			)));
		}
		Ok(Self(pattern))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}

	/// Whether `key` matches, where `*` stands for any run of characters, `/` included.
	pub fn matches(&self, key: &str) -> bool {
		glob(self.0.as_bytes(), key.as_bytes())
	}
}

impl TryFrom<String> for ToolPattern {
	type Error = Error;
	fn try_from(value: String) -> Result<Self> {
		Self::new(value)
	}
}

impl From<ToolPattern> for String {
	fn from(value: ToolPattern) -> Self {
		value.0
	}
}

/// Iterative `*` matching with single backtracking, linear in practice and never recursive,
/// so a hostile pattern cannot blow the stack.
fn glob(pattern: &[u8], text: &[u8]) -> bool {
	let (mut p, mut t) = (0, 0);
	let mut star: Option<(usize, usize)> = None;
	while t < text.len() {
		if p < pattern.len() && pattern[p] == b'*' {
			star = Some((p, t));
			p += 1;
		} else if p < pattern.len() && pattern[p] == text[t] {
			p += 1;
			t += 1;
		} else if let Some((star_p, star_t)) = star {
			p = star_p + 1;
			t = star_t + 1;
			star = Some((star_p, star_t + 1));
		} else {
			return false;
		}
	}
	pattern[p..].iter().all(|&c| c == b'*')
}

/// A Federation Tool Request, Allowance or Block: sorted, without duplicates.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<ToolPattern>", into = "Vec<ToolPattern>")]
pub struct ToolList(Vec<ToolPattern>);

impl ToolList {
	pub fn new(patterns: impl IntoIterator<Item = ToolPattern>) -> Result<Self> {
		let mut patterns: Vec<_> = patterns.into_iter().collect();
		patterns.sort();
		patterns.dedup();
		if patterns.len() > MAX_PATTERNS {
			return Err(Error::Invalid(format!(
				"a tool list holds at most {MAX_PATTERNS} patterns"
			)));
		}
		Ok(Self(patterns))
	}

	pub fn defaults() -> Self {
		Self::new(
			DEFAULT_TOOLS
				.iter()
				.map(|name| ToolPattern((*name).to_owned())),
		)
		.expect("default tools are valid patterns")
	}

	pub fn patterns(&self) -> &[ToolPattern] {
		&self.0
	}

	/// Whether a pattern names `key`. A builtin is matched under its [`current_key`] and, so a
	/// list written before #1008 keeps its meaning, under the Workspace tool name it replaces.
	pub fn matches(&self, key: &str) -> bool {
		let key = current_key(key);
		let former = former_key(key);
		self.0.iter().any(|pattern| {
			pattern.matches(key) || former.is_some_and(|former| pattern.matches(former))
		})
	}

	/// The list with `pattern` added, as an answer "add to the list" does.
	pub fn with(&self, pattern: ToolPattern) -> Result<Self> {
		Self::new(self.0.iter().cloned().chain([pattern]))
	}

	/// The patterns of both lists, as the Request a Home sends once its people allowed more
	/// tools for one Run only.
	pub fn union(&self, other: &Self) -> Result<Self> {
		Self::new(self.0.iter().chain(&other.0).cloned())
	}

	/// The list without `pattern`, an exact entry; a list that lacks it is unchanged.
	pub fn without(&self, pattern: &ToolPattern) -> Self {
		Self(
			self.0
				.iter()
				.filter(|item| *item != pattern)
				.cloned()
				.collect(),
		)
	}

	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}
}

impl TryFrom<Vec<ToolPattern>> for ToolList {
	type Error = Error;
	fn try_from(value: Vec<ToolPattern>) -> Result<Self> {
		Self::new(value)
	}
}

impl From<ToolList> for Vec<ToolPattern> {
	fn from(value: ToolList) -> Self {
		value.0
	}
}

/// One egress host or `*` host pattern a Home lets its remote Runs' commands reach.
#[derive(
	Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(try_from = "String", into = "String")]
pub struct HostPattern(String);

impl HostPattern {
	pub fn new(pattern: impl Into<String>) -> Result<Self> {
		let pattern = pattern.into();
		let valid =
			|c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | '*');
		if pattern.is_empty() || pattern.len() > 253 || !pattern.chars().all(valid) {
			return Err(Error::Invalid(
				"host pattern must be 1 to 253 lowercase letters, digits or -.*".into(),
			));
		}
		Ok(Self(pattern))
	}

	pub fn as_str(&self) -> &str {
		&self.0
	}

	pub fn matches(&self, host: &str) -> bool {
		glob(self.0.as_bytes(), host.to_ascii_lowercase().as_bytes())
	}
}

impl TryFrom<String> for HostPattern {
	type Error = Error;
	fn try_from(value: String) -> Result<Self> {
		Self::new(value)
	}
}

impl From<HostPattern> for String {
	fn from(value: HostPattern) -> Self {
		value.0
	}
}

/// What a Home asks a receiving Node for, as carried by each Remote Grant in the shape of an
/// RFC 9396 `authorization_details` entry: `actions` are tool patterns, `locations` egress hosts.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolAuthorizationDetail {
	#[serde(rename = "type")]
	pub kind: String,
	pub actions: ToolList,
	#[serde(default)]
	pub locations: Vec<HostPattern>,
}

impl ToolAuthorizationDetail {
	pub fn new(request: &FederationToolRequest) -> Self {
		Self {
			kind: AUTHORIZATION_DETAIL_TYPE.into(),
			actions: request.tools.clone(),
			locations: request.hosts.clone(),
		}
	}

	pub fn request(&self) -> Result<FederationToolRequest> {
		if self.kind != AUTHORIZATION_DETAIL_TYPE {
			return Err(Error::Invalid(format!(
				"unsupported authorization detail type {}",
				self.kind
			)));
		}
		Ok(FederationToolRequest {
			tools: self.actions.clone(),
			hosts: self.locations.clone(),
		})
	}
}

/// The tools and egress hosts one Node asks another Node to let its remote Runs use.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FederationToolRequest {
	pub tools: ToolList,
	#[serde(default)]
	pub hosts: Vec<HostPattern>,
}

impl FederationToolRequest {
	/// The Request with the tools the Home's people allowed for one Run only (ADR 0139): the
	/// receiver reads one Request, so a Run-only answer travels inside it.
	pub fn with_run_tools(&self, run_only: &ToolList) -> Result<Self> {
		Ok(Self {
			tools: self.tools.union(run_only)?,
			hosts: self.hosts.clone(),
		})
	}

	pub fn defaults() -> Self {
		Self {
			tools: ToolList::defaults(),
			hosts: Vec::new(),
		}
	}

	/// Whether a command may reach `host`: the Home must name it as well as the receiver's
	/// Scratch Space settings.
	pub fn allows_host(&self, host: &str) -> bool {
		self.hosts.iter().any(|pattern| pattern.matches(host))
	}
}

/// Which side lacks a tool a remote Run called.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Lacking {
	pub home: bool,
	pub receiver: bool,
}

/// The tool a remote Run's paused call needs and which sides lack it, recorded on the pause so
/// the people who hold the lists can be asked and can answer (ADR 0139).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToolAsk {
	/// The key the lists match, [`list_key`] of the called tool.
	pub key: String,
	pub lacking: Lacking,
}

/// Which side's people answer an ask: the Home's, who edit the Request, or the receiving
/// Node's, who edit the Allowance and the Block.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AskSide {
	Home,
	Receiver,
}

/// How the people of one side answer an ask (decision 10).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AskChoice {
	/// Allow the tool for this Run only.
	RunOnly,
	/// Add the tool, or a pattern naming it, to the side's list.
	Add,
	/// Decline the call; the Run goes on without it.
	Decline,
	/// Never offer the tool to this peer; the receiving side only.
	Block,
}

impl AskChoice {
	/// Whether `side` may answer this way: only the receiver keeps a Block.
	pub fn allowed_on(self, side: AskSide) -> bool {
		!matches!((self, side), (Self::Block, AskSide::Home))
	}

	/// Whether the answer resumes the paused Run so that its next attempt meets the new lists:
	/// allowed, the call runs; blocked, it answers the words of an unknown tool. A decline
	/// resumes the Run through the Declined Call itself.
	pub fn resumes_the_run(self) -> bool {
		!matches!(self, Self::Decline)
	}
}

/// Whether `key` names exactly one tool: a valid list entry without `*`. An asked key always
/// does, since the worker records [`list_key`] of the called tool; a key that does not would
/// let an answer list every tool the pattern matches (a receiving Node naming `*` to the Home).
pub fn names_one_tool(key: &str) -> bool {
	!key.contains('*') && ToolPattern::new(key).is_ok()
}

/// What an answer adds to a list: `pattern`, which has to match the asked `key` or the
/// answer would leave the Run paused on the same call, or the exact key. The asked key must
/// name one tool ([`names_one_tool`]).
pub fn answered_pattern(key: &str, pattern: Option<&str>) -> Result<ToolPattern> {
	if !names_one_tool(key) {
		return Err(Error::Invalid(
			"the asked tool is not a single tool name".into(),
		));
	}
	let Some(pattern) = pattern.map(str::trim).filter(|pattern| !pattern.is_empty()) else {
		return ToolPattern::new(key);
	};
	let pattern = ToolPattern::new(pattern)?;
	if !pattern.matches(key) {
		return Err(Error::Invalid(
			"the pattern has to match the tool that is asked about".into(),
		));
	}
	Ok(pattern)
}

/// Whether one side's list holders may answer the call `call` about `key` now, and so
/// resume the Run: it is paused, the pause is the Authority Pause that stopped exactly that
/// call because that side's lists lack `key`, and nothing has paused the Run since.
///
/// The worker's Authority Pause names no control source, so the Run's source becomes
/// `System`. A person's pause laid over it (`Tenant`, the Home's people included) or a Safety
/// Stop (`DeploymentAdministrator`) replaces the source and keeps the paused call; only its
/// own holder lifts that pause (ADR 0101; ADR 0118 as amended limits the receiver's people
/// to the list ask). A page that shows an older call or key no longer matches either.
pub fn may_answer(
	control: crate::RunControl,
	source: crate::ControlSource,
	paused: Option<&crate::run_state::PausedCall>,
	call: &str,
	key: &str,
	side: AskSide,
) -> bool {
	control == crate::RunControl::Paused
		&& source == crate::ControlSource::System
		&& paused.is_some_and(|paused| {
			paused.key == call
				&& paused.ask.as_ref().is_some_and(|ask| {
					ask.key == key
						&& match side {
							AskSide::Home => ask.lacking.home,
							AskSide::Receiver => ask.lacking.receiver,
						}
				})
		})
}

/// What a remote Run's call to one tool may do now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolVerdict {
	Usable,
	/// Stop the Run and ask the side, or both sides, that lack the tool.
	Ask(Lacking),
	/// Not offered: Reach never, or blocked. Looks the same as a tool that does not exist.
	Unavailable,
}

/// Everything that decides one remote Run's tools between Nodes of different Tenants.
#[derive(Clone, Copy, Debug)]
pub struct RemoteToolLists<'a> {
	pub request: &'a ToolList,
	pub allowance: &'a ToolList,
	pub block: &'a ToolList,
	/// Tools the Home's people allowed for this Run only.
	pub run_request: &'a ToolList,
	/// Tools the receiver's people allowed for this Run only.
	pub run_allowance: &'a ToolList,
}

/// [`RemoteToolLists`] that owns its lists, as a port hands them over.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedRemoteToolLists {
	pub request: ToolList,
	pub allowance: ToolList,
	pub block: ToolList,
	pub run_request: ToolList,
	pub run_allowance: ToolList,
}

impl OwnedRemoteToolLists {
	pub fn lists(&self) -> RemoteToolLists<'_> {
		RemoteToolLists {
			request: &self.request,
			allowance: &self.allowance,
			block: &self.block,
			run_request: &self.run_request,
			run_allowance: &self.run_allowance,
		}
	}
}

impl RemoteToolLists<'_> {
	pub fn decide(&self, reach: ToolReach, key: &str) -> ToolVerdict {
		match reach {
			ToolReach::Never => return ToolVerdict::Unavailable,
			ToolReach::Run => return ToolVerdict::Usable,
			_ => {}
		}
		if self.block.matches(key) {
			return ToolVerdict::Unavailable;
		}
		let home = self.request.matches(key) || self.run_request.matches(key);
		let receiver = self.allowance.matches(key) || self.run_allowance.matches(key);
		if home && receiver {
			ToolVerdict::Usable
		} else {
			ToolVerdict::Ask(Lacking {
				home: !home,
				receiver: !receiver,
			})
		}
	}

	/// Whether the receiver lets the peer see `key` through `scoped/tools/discover`.
	pub fn discoverable(allowance: &ToolList, block: &ToolList, key: &str) -> bool {
		allowance.matches(key) && !block.matches(key)
	}
}

/// The `core_capabilities` flags an Agent card shown to a peer must clear because `block`
/// names a builtin tool the flag turns on. A card that kept `shell: true` with `shell`
/// blocked would tell the peer a blocked tool from a missing one (decision 14). A flag goes
/// as soon as any of its tools is blocked, so the card never offers more than
/// `scoped/tools/discover` does. Sorted, without duplicates.
pub fn blocked_core_capabilities(block: &ToolList) -> Vec<&'static str> {
	use crate::tool::ALL_BUILTINS;
	use crate::tool::contract::{CorePermission, builtin_contract};
	let mut flags: Vec<&'static str> = ALL_BUILTINS
		.iter()
		.filter(|name| block.matches(name))
		.filter_map(|name| builtin_contract(name)?.authorization.core)
		// The `CoreCapabilities` field that grants the permission directly.
		.map(|permission| match permission {
			CorePermission::Files => "files",
			CorePermission::Shell => "shell",
			CorePermission::Python => "python",
			CorePermission::Patch => "patch",
			CorePermission::Skills => "skills",
			CorePermission::Sharing => "sharing",
			CorePermission::Outbound => "outbound",
			CorePermission::ExternalAgent => "external_agent",
		})
		.collect();
	flags.sort_unstable();
	flags.dedup();
	flags
}

#[cfg(test)]
mod tests;
