//! Data flows a Tenant Administrator approved for one Script tool version
//! (#1657 d7, #1868 d16, d17, d19).
//!
//! A Script tool reads and writes in its Run's Node. An approved flow lets one
//! version read one kind of data in one more Node of the Tenant, for one
//! destination. [`permit`] decides about an output from what the server recorded
//! of the reads behind it, never from what the script says.
use super::effects::{AidashDataKind, DeclaredEffect, DeclaredEffects};
use crate::{Error, Result, nodes::NodeName};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt, str::FromStr};
use uuid::Uuid;

#[cfg(test)]
mod tests;

/// Where data comes from.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum FlowSource {
	/// Data of no Node, such as a Budget of the whole Tenant.
	Tenant,
	Node(NodeName),
}

/// No Node has this name: a Node name has three parts.
const TENANT: &str = "tenant";

impl fmt::Display for FlowSource {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Tenant => f.write_str(TENANT),
			Self::Node(node) => node.fmt(f),
		}
	}
}

impl From<FlowSource> for String {
	fn from(source: FlowSource) -> Self {
		source.to_string()
	}
}

impl TryFrom<String> for FlowSource {
	type Error = Error;
	fn try_from(raw: String) -> Result<Self> {
		if raw == TENANT {
			return Ok(Self::Tenant);
		}
		NodeName::parse(&raw).map(Self::Node)
	}
}

/// Where a version wants its output to go, before anyone approved it: `bell`,
/// `collection:<name>` or `topic:<topic>`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum FlowTarget {
	Bell,
	Collection(String),
	/// A topic, or `<topic>.*` for every topic with one more part.
	Topic(String),
}

impl FlowTarget {
	/// The effect a version must declare to write there at all.
	pub fn effect(&self) -> DeclaredEffect {
		match self {
			Self::Bell => DeclaredEffect::Notify,
			Self::Collection(_) => DeclaredEffect::RecordsWrite,
			Self::Topic(_) => DeclaredEffect::EventsEmit,
		}
	}
}

impl fmt::Display for FlowTarget {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Bell => f.write_str("bell"),
			Self::Collection(name) => write!(f, "collection:{name}"),
			Self::Topic(topic) => write!(f, "topic:{topic}"),
		}
	}
}

impl FromStr for FlowTarget {
	type Err = Error;
	fn from_str(raw: &str) -> Result<Self> {
		let named = |name: &str| {
			let fixed = name.strip_suffix(".*").unwrap_or(name);
			!fixed.is_empty()
				&& name.len() <= 256
				&& !fixed.contains('*')
				&& !name.contains(|c: char| c.is_control() || c.is_whitespace())
		};
		if raw == "bell" {
			return Ok(Self::Bell);
		}
		match raw.split_once(':') {
			Some(("collection", name)) if named(name) && !name.contains('*') => {
				Ok(Self::Collection(name.to_owned()))
			}
			Some(("topic", topic)) if named(topic) => Ok(Self::Topic(topic.to_owned())),
			_ => Err(Error::Invalid(format!(
				"a data flow goes to 'bell', 'collection:<name>' or 'topic:<topic>', not '{raw}'"
			))),
		}
	}
}

impl From<FlowTarget> for String {
	fn from(target: FlowTarget) -> Self {
		target.to_string()
	}
}

impl TryFrom<String> for FlowTarget {
	type Error = Error;
	fn try_from(raw: String) -> Result<Self> {
		raw.parse()
	}
}

/// How much of the data an output has to be about.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FlowCoverage {
	/// What the acting person can read.
	#[default]
	Visible,
	/// All Tasks of the whole Tenant, or no output.
	Complete,
}

/// What a version may send past its Node once a Tenant Administrator approved it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DeclaredFlow {
	#[schemars(with = "BTreeSet<String>")]
	pub read: BTreeSet<DeclaredEffect>,
	#[schemars(with = "String")]
	pub to: FlowTarget,
	#[serde(default)]
	pub coverage: FlowCoverage,
}

/// The data whose completeness the server can establish.
pub const COMPLETE_READ: DeclaredEffect = DeclaredEffect::Aidash(AidashDataKind::Tasks);

/// Refuses flows that the version's own effects do not allow, or that say two
/// things about one destination.
pub fn validate_declared_flows(flows: &[DeclaredFlow], effects: &DeclaredEffects) -> Result<()> {
	// Whatever the script read could go along with a question or a request, and
	// no approval names those destinations.
	if !flows.is_empty()
		&& let Some(effect) = effects.iter().find(|effect| {
			matches!(
				effect,
				DeclaredEffect::ExternalService(_)
					| DeclaredEffect::Model(_)
					| DeclaredEffect::Agent(_)
			)
		}) {
		return Err(Error::Invalid(format!(
			"a Script tool with data flows cannot declare '{effect}'"
		)));
	}
	let mut targets = BTreeSet::new();
	for flow in flows {
		let to = &flow.to;
		if !targets.insert(to) {
			return Err(Error::Invalid(format!("two data flows go to '{to}'")));
		}
		if flow.read.is_empty() {
			return Err(Error::Invalid(format!(
				"the data flow to '{to}' reads nothing"
			)));
		}
		for effect in flow.read.iter().chain([&to.effect()]) {
			if !effects.contains(effect) {
				return Err(Error::Invalid(format!(
					"the data flow to '{to}' needs the declared effect '{effect}'"
				)));
			}
		}
		if let Some(effect) = flow.read.iter().find(|effect| {
			!matches!(
				effect,
				DeclaredEffect::RecordsRead | DeclaredEffect::Aidash(_)
			)
		}) {
			return Err(Error::Invalid(format!(
				"'{effect}' reads no data of a Node"
			)));
		}
		if flow.coverage == FlowCoverage::Complete && !flow.read.contains(&COMPLETE_READ) {
			return Err(Error::Invalid(format!(
				"complete coverage needs '{COMPLETE_READ}'"
			)));
		}
	}
	Ok(())
}

/// Where an output goes. Whoever reads the destination reads the output.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FlowDestination {
	/// The notices of the Duty's own requester.
	RequesterBell,
	/// The Records of one Collection in the Run's Node.
	Collection { id: Uuid },
	/// A topic of the Run's Node; in an approval also `<topic>.*`.
	Topic { topic: String },
}

impl FlowDestination {
	/// Whether an approval for this destination covers an output to `output`.
	pub fn covers(&self, output: &Self) -> bool {
		if let (Self::Topic { topic: approved }, Self::Topic { topic }) = (self, output)
			&& let Some(prefix) = approved.strip_suffix('*')
		{
			return topic
				.strip_prefix(prefix)
				.is_some_and(|last| !last.is_empty() && !last.contains('.'));
		}
		self == output
	}
}

/// One approved flow: a source and a destination together. Two flows never
/// combine into a third.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ApprovedFlow {
	pub source: FlowSource,
	pub read: DeclaredEffect,
	pub destination: FlowDestination,
	/// What the version declares for the destination. An approval cannot lower it.
	pub coverage: FlowCoverage,
}

impl ApprovedFlow {
	/// Whether an output to `destination` that used this flow has to be about
	/// all of the data.
	pub fn needs_everything(&self, destination: &FlowDestination) -> bool {
		self.coverage == FlowCoverage::Complete && self.destination.covers(destination)
	}
}

/// What the server recorded of one read that an output may depend on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowRead {
	pub source: FlowSource,
	pub read: DeclaredEffect,
	/// Whether the server saw the whole of this data in this Node read, with
	/// nothing withheld. Reading everything where there is nothing counts.
	pub complete: bool,
}

/// What a [`FlowCoverage`] comes to for one output. The version declares it, and
/// approvals cannot lower it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Coverage {
	Visible,
	/// All `read` data of every Node in `population`, which the server lists.
	Complete {
		read: DeclaredEffect,
		population: BTreeSet<NodeName>,
	},
}

/// Leave to write one output to one destination. Only [`permit`] makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "an output needs its permit"]
pub struct OutputPermit {
	destination: FlowDestination,
	crosses_nodes: bool,
}

impl OutputPermit {
	pub fn destination(&self) -> &FlowDestination {
		&self.destination
	}

	/// Whether data of another Node is behind the output.
	pub fn crosses_nodes(&self) -> bool {
		self.crosses_nodes
	}
}

fn is_own(own: &NodeName, source: &FlowSource) -> bool {
	matches!(source, FlowSource::Node(node) if node == own)
}

/// Whether a Run in `own` may ask for `read` in `source`. Where the data may go
/// is decided again for every output.
pub fn may_read(
	own: &NodeName,
	source: &FlowSource,
	read: &DeclaredEffect,
	flows: &[ApprovedFlow],
) -> bool {
	is_own(own, source)
		|| flows
			.iter()
			.any(|flow| flow.source == *source && flow.read == *read)
}

/// Decides about an output of a Run in `own` that depends on `reads`. The
/// refusals name no Node and no number, since the caller may not know either.
pub fn permit(
	own: &NodeName,
	reads: &[FlowRead],
	destination: FlowDestination,
	coverage: &Coverage,
	flows: &[ApprovedFlow],
) -> Result<OutputPermit> {
	let mut crosses_nodes = false;
	for read in reads {
		if is_own(own, &read.source) {
			continue;
		}
		crosses_nodes = true;
		if !flows.iter().any(|flow| {
			flow.source == read.source
				&& flow.read == read.read
				&& flow.destination.covers(&destination)
		}) {
			return Err(Error::Invalid(
				"no approved data flow lets this output use data from outside its Node".into(),
			));
		}
	}
	if !covers(reads, coverage) {
		return Err(Error::Invalid(
			"this output needs all of the data it is about, and some was not read".into(),
		));
	}
	Ok(OutputPermit {
		destination,
		crosses_nodes,
	})
}

fn covers(reads: &[FlowRead], coverage: &Coverage) -> bool {
	let Coverage::Complete { read, population } = coverage else {
		return true;
	};
	let of_kind = || reads.iter().filter(|seen| seen.read == *read);
	// A partial read beside a complete one may be the one the output used.
	let nothing_partial = of_kind().all(|seen| seen.complete);
	let read_in: BTreeSet<_> = of_kind().map(|seen| seen.source.clone()).collect();
	let whole: BTreeSet<_> = population.iter().cloned().map(FlowSource::Node).collect();
	// A Node outside the population would be counted as part of it.
	nothing_partial && !whole.is_empty() && read_in == whole
}

/// Whether a result says nothing but that the script ended: an empty Watcher
/// result, or (when `is_router` is true) a Router's `act` or `drop`. Only this
/// may leave a Run that read data from outside its Node, because the result
/// has no approved destination.
pub fn says_nothing_for(output: &serde_json::Value, is_router: bool) -> bool {
	use serde_json::Value;
	match output {
		Value::Null => true,
		Value::Array(items) => items.is_empty(),
		Value::Object(fields) => match fields.get("action") {
			Some(action) if is_router => {
				fields.len() == 1 && (action == "act" || action == "drop")
			}
			Some(_) => false,
			None => fields.is_empty(),
		},
		_ => false,
	}
}

/// Whether a result says nothing but that the script ended, including a
/// Router's `act` or `drop`. Callers that know whether the invocation is a
/// Router should prefer [`says_nothing_for`].
pub fn says_nothing(output: &serde_json::Value) -> bool {
	says_nothing_for(output, true)
}

/// Refuses an output that no flow can name, such as a log line or the input
/// of another tool, once data of another Node is behind it.
pub fn require_own_node(own: &NodeName, reads: &[FlowRead]) -> Result<()> {
	if reads.iter().all(|read| is_own(own, &read.source)) {
		return Ok(());
	}
	Err(Error::Invalid(
		"data from outside its Node may leave this Script tool only through an approved data flow"
			.into(),
	))
}
