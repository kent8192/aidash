use super::evidence::EvidenceRequirement;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Topology {
	pub participants: Vec<Participant>,
	pub threads: Vec<Thread>,
	pub entry_points: Vec<String>,
	pub exit_points: Vec<String>,
	#[schemars(length(min = 1, max = 500))]
	pub why_entry_exit: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub load_balancing: Vec<LoadBalancing>,
}

impl Topology {
	/// The free texts. Names, routes and evidence requirements are not among them,
	/// and neither is a shorthand item, whose text is also its identity.
	pub(super) fn texts_mut(&mut self) -> impl Iterator<Item = &mut String> {
		let Self {
			participants,
			threads,
			why_entry_exit,
			load_balancing,
			entry_points: _,
			exit_points: _,
		} = self;
		participants
			.iter_mut()
			.map(Participant::why_mut)
			.chain(threads.iter_mut().map(|thread| &mut thread.why))
			.chain([why_entry_exit])
			.chain(load_balancing.iter_mut().flat_map(|queue| {
				let items = match &mut queue.source {
					Some(QueueSource::Items { items }) => items.as_mut_slice(),
					_ => &mut [],
				};
				[&mut queue.completion_criteria, &mut queue.why]
					.into_iter()
					.chain(items.iter_mut().flat_map(|item| {
						match item {
							QueueItemInput::Structured(item) => Some(item),
							QueueItemInput::Shorthand(_) => None,
						}
						.into_iter()
						.flat_map(QueueItemSpec::texts_mut)
					}))
			}))
	}
}

// Keep each wire variant closed while giving callers pure Registry or identity
// references. Agent instructions, roles, tools, Secrets, and models live on the
// Registry definition; work-specific instructions live on the Task (ADR 0193).
// The one exception is `model`: an Agent seat names an approved model only when
// its Agent definition leaves the model unset (ADR 0192). Validation refuses it
// on every other kind of seat.
macro_rules! participants {
    ($($kind:ident($key:ident: $ty:ty $(, $extra:ident: $extra_ty:ty)?)),+) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
        #[serde(rename_all = "snake_case")]
        pub enum ParticipantKind { $($kind),+ }

        impl ParticipantKind {
            pub fn name(self) -> &'static str {
                match self { $(Self::$kind => stringify!($key)),+ }
            }
        }

        #[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
        #[serde(untagged, deny_unknown_fields)]
        #[schemars(rename = "TopologyParticipant")]
        pub enum Participant {
            $($kind {
                $key: $ty,
                $(
                    #[serde(default, skip_serializing_if = "Option::is_none")]
                    $extra: Option<$extra_ty>,
                )?
                id: String,
                #[schemars(length(min = 1, max = 500))]
                why: String,
                #[serde(default, skip_serializing_if = "Option::is_none")]
                model: Option<String>,
            }),+
        }

        impl Participant {
            pub fn id(&self) -> &str { match self { $(Self::$kind { id, .. } => id),+ } }
            pub fn why(&self) -> &str { match self { $(Self::$kind { why, .. } => why),+ } }
            pub(super) fn why_mut(&mut self) -> &mut String {
                match self { $(Self::$kind { why, .. } => why),+ }
            }
            pub fn model(&self) -> Option<&str> {
                match self { $(Self::$kind { model, .. } => model.as_deref()),+ }
            }
            pub fn kind(&self) -> ParticipantKind {
                match self { $(Self::$kind { .. } => ParticipantKind::$kind),+ }
            }
        }
    }
}

participants!(
	Agent(agent: String),
	ExternalAgent(external_agent: String),
	Person(person: String),
	Node(node: String, agent: String)
);

impl Participant {
	/// Compare the seat and its principal. Model choices and the reason for
	/// including the seat are separate from its identity.
	pub fn same_identity(&self, next: &Self) -> bool {
		self.id() == next.id()
			&& match (self, next) {
				(Participant::Agent { agent: a, .. }, Participant::Agent { agent: b, .. }) => {
					a == b
				}
				(Participant::Person { person: a, .. }, Participant::Person { person: b, .. }) => {
					a == b
				}
				(
					Participant::ExternalAgent {
						external_agent: a, ..
					},
					Participant::ExternalAgent {
						external_agent: b, ..
					},
				) => a == b,
				(
					Participant::Node {
						node: a, agent: x, ..
					},
					Participant::Node {
						node: b, agent: y, ..
					},
				) => a == b && x == y,
				_ => false,
			}
	}
}

pub type Pair = [String; 2];

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TopologyThread")]
pub struct Thread {
	pub id: String,
	pub participants: Vec<String>,
	pub writers: Vec<String>,
	pub ask: Vec<Pair>,
	pub pass: Vec<Pair>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub back: Vec<BackPass>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub wake: Option<Wake>,
	#[schemars(length(min = 1, max = 500))]
	pub why: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Wake {
	Named,
	All,
	Moderator(String),
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(transform = back_pass_schema)]
pub struct BackPass {
	pub pair: Pair,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	#[schemars(range(min = 1, max = u64::MAX))]
	pub rounds: Option<u64>,
	#[serde(
		default,
		deserialize_with = "explicit_control",
		skip_serializing_if = "Option::is_none"
	)]
	#[schemars(with = "LoopControl")]
	pub control: Option<LoopControl>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoopControl {
	Fixed,
	BreakContinue,
}

// The OpenAPI exporter reads a schema as either an object or a union.
// Keep each complete object in its own branch so both constraints survive.
fn back_pass_schema(schema: &mut schemars::Schema) {
	use serde_json::json;
	let mut bounded = schema.as_value().clone();
	let mut unbounded = bounded.clone();
	bounded["required"] = json!(["pair", "rounds"]);
	bounded["properties"]["rounds"]["type"] = json!("integer");
	unbounded["properties"]["rounds"] = json!({"type":"null"});
	unbounded["properties"]["control"] = json!({"type":"string","enum":["break_continue"]});
	*schema = schemars::json_schema!({"anyOf": [bounded, unbounded]});
}

fn explicit_control<'de, D: serde::Deserializer<'de>>(
	input: D,
) -> Result<Option<LoopControl>, D::Error> {
	LoopControl::deserialize(input).map(Some)
}

impl BackPass {
	pub fn control(&self) -> LoopControl {
		match self.rounds {
			Some(_) => self.control.unwrap_or(LoopControl::Fixed),
			None => LoopControl::BreakContinue,
		}
	}
}

impl Thread {
	pub(super) fn is_board(&self) -> bool {
		self.participants.len() >= 3 || self.wake.is_some()
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AcceptanceRequirement {
	#[schemars(length(min = 1))]
	pub recipients: Vec<String>,
	#[serde(default)]
	pub require_evidence: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadBalancing {
	/// A downstream Goal condition evaluated after judgment and Fold.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub acceptance: Option<AcceptanceRequirement>,
	pub queue: String,
	#[schemars(length(min = 1))]
	pub members: Vec<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub source: Option<QueueSource>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub scaling: Option<QueueScaling>,
	/// What done means for an item of this queue; an item's own
	/// `completion_criteria` overrides it (#1403).
	#[schemars(length(min = 1, max = 500))]
	pub completion_criteria: String,
	/// Structured evidence requirements verified by Aidash for every item
	/// in this queue (ADR 0211, #1558).
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub evidence_requirements: Vec<EvidenceRequirement>,
	#[schemars(length(min = 1, max = 500))]
	pub why: String,
}

impl LoadBalancing {
	/// The criteria an item is judged against: its own when it states one,
	/// otherwise the queue's.
	pub fn effective_criteria<'a>(&'a self, item: &'a QueueItemSpec) -> &'a str {
		item.completion_criteria
			.as_deref()
			.filter(|own| !own.trim().is_empty())
			.unwrap_or(&self.completion_criteria)
	}

	/// Combined structured evidence requirements for `item` (queue requirements
	/// plus additive item requirements, deduplicated in first-seen order).
	pub fn effective_evidence(
		&self,
		item: &QueueItemSpec,
	) -> Result<Vec<EvidenceRequirement>, String> {
		use super::{EvidenceSource, QueueItemInputValue};
		let mut checks = self.evidence_requirements.clone();
		checks.extend_from_slice(&item.evidence_requirements);
		for check in &mut checks {
			let independent = matches!(check, EvidenceRequirement::IndependentReading { .. });
			if let EvidenceRequirement::IndependentReading { source, .. }
			| EvidenceRequirement::PageImage { source, .. } = check
			{
				if *source == EvidenceSource::Input {
					let [QueueItemInputValue::Media(input)] = item.inputs.as_slice() else {
						return Err("Bind $input to exactly one structured media input. Text or multiple inputs cannot identify a page.".into());
					};
					*source = EvidenceSource::Bound(input.clone());
				}
				if independent
					&& !matches!(
						source,
						EvidenceSource::Bound(crate::media::MediaSourceRef::Drive { .. })
					) {
					return Err("Independent reading requires a Drive node and path. Reference files and attachments require an authorized file_id or attachment_id unavailable from the name alone.".into());
				}
			}
		}
		Ok(super::evidence::deduplicate(&checks))
	}

	/// Validate effective evidence requirements for a single item against `doc`,
	/// including bounded safe fields, declared routes, and independent reader reachability.
	/// `mode` is `Admission` for a new item and `Replay` for one the queue already stores.
	pub fn validate_item_evidence(
		&self,
		doc: &Topology,
		spec: &QueueItemSpec,
		mode: super::validation::ValidationMode,
	) -> Result<(), String> {
		super::evidence::validate_item_evidence(self, doc, spec, mode)
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum QueueSource {
	Items { items: Vec<QueueItemInput> },
	ManifestPath { manifest_path: String },
	Glob { glob: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum QueueItemInput {
	Shorthand(String),
	Structured(QueueItemSpec),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueueItemSpec {
	pub item_id: String,
	pub instruction: String,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub inputs: Vec<super::QueueItemInputValue>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub completion_criteria: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub evidence_requirements: Vec<EvidenceRequirement>,
}

impl QueueItemSpec {
	/// The free texts: the instruction, the criteria and the inputs in words.
	pub(super) fn texts_mut(&mut self) -> impl Iterator<Item = &mut String> {
		let Self {
			instruction,
			completion_criteria,
			inputs,
			item_id: _,
			evidence_requirements: _,
		} = self;
		[instruction]
			.into_iter()
			.chain(completion_criteria)
			.chain(inputs.iter_mut().filter_map(|input| match input {
				super::QueueItemInputValue::Text(text) => Some(text),
				super::QueueItemInputValue::Media(_) => None,
			}))
	}
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScalingMode {
	#[default]
	Dynamic,
}

/// Host-managed dynamic scaling. The protective concurrency ceiling is not
/// part of this contract: a person owns it per (Thread, queue) through the
/// queue limit control, and the Conductor never chooses it (ADR 0193).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QueueScaling {
	#[serde(default)]
	pub mode: ScalingMode,
}

/// Drop a person-owned ceiling a Saved Topology saved before the limit moved
/// outside the document (ADR 0193). A saved team still names its queues with
/// their `source` and `mode`; a person sets the limit for the Thread after
/// starting it.
pub fn drop_person_limits(document: &mut serde_json::Value) {
	let Some(entries) = document
		.get_mut("load_balancing")
		.and_then(serde_json::Value::as_array_mut)
	else {
		return;
	};
	for entry in entries {
		let Some(scaling) = entry
			.get_mut("scaling")
			.and_then(serde_json::Value::as_object_mut)
		else {
			continue;
		};
		scaling.remove("max_concurrency");
		scaling.remove("why_limit");
	}
}
