use super::{document::*, relations};
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_DOCUMENT_BYTES: usize = 256 * 1024;

/// A host advertises its vocabulary independently of document decoding.
pub struct Support<'a> {
	pub participants: &'a [ParticipantKind],
	/// The Tenant ceiling for bounded and unbounded Back Passes.
	pub max_rounds: u64,
	/// Whether a standing Duty may be left for the user of a Playbook to choose.
	pub open_duties: bool,
}

/// The rounds ceiling a Tenant uses until a person sets another one.
pub const DEFAULT_MAX_ROUNDS: u64 = 32;
/// The highest rounds ceiling a person may set.
pub const MAX_ROUNDS_LIMIT: u64 = 1000;

pub const ALL_PARTICIPANTS: Support<'static> = Support {
	max_rounds: DEFAULT_MAX_ROUNDS,
	open_duties: false,
	participants: &[
		ParticipantKind::Agent,
		ParticipantKind::ExternalAgent,
		ParticipantKind::Person,
		ParticipantKind::Node,
	],
};

/// Whether Topology validation is admitting a new document or replaying a
/// historical `TopologyApplied` Journal event (ADR 0252).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ValidationMode {
	#[default]
	Admission,
	Replay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
	Form,
	EntryExit,
	Reachability,
	Carriers,
	Cycles,
	PeopleAndNodes,
	Boards,
	SimplePassing,
	NamedEntities,
	Authority,
	Models,
	WorkQueues,
	Rounds,
}

#[derive(Debug, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Violation {
	pub rule: Rule,
	pub code: &'static str,
	pub path: String,
	pub message: String,
}

impl Violation {
	pub fn new(
		rule: Rule,
		code: &'static str,
		path: impl Into<String>,
		message: impl Into<String>,
	) -> Self {
		Self {
			rule,
			code,
			path: path.into(),
			message: message.into(),
		}
	}
}

/// Enforce the byte limit and decode the closed wire format, before a host
/// resolves the named entities. Violation paths use JSON Pointer.
pub fn decode(input: &str) -> Result<Topology, Vec<Violation>> {
	if input.len() > MAX_DOCUMENT_BYTES {
		return Err(vec![Violation::new(
			Rule::Form,
			"document_size",
			"",
			"Shorten the Topology document to at most 256 KiB of UTF-8 JSON.",
		)]);
	}
	serde_json::from_str(input).map_err(|error| {
		let errors = super::form::errors(input, error);
		if errors.iter().any(|v| v.code == "shape_removed") {
			errors
		} else {
			person_limit(input).unwrap_or(errors)
		}
	})
}

/// A person sets the concurrency ceiling through the queue limit control.
fn person_limit(input: &str) -> Option<Vec<Violation>> {
	const FIELDS: [&str; 2] = ["max_concurrency", "why_limit"];
	if !FIELDS.iter().any(|field| input.contains(field)) {
		return None;
	}
	let document: serde_json::Value = serde_json::from_str(input).ok()?;
	let mut violations = Vec::new();
	for (i, entry) in document
		.get("load_balancing")?
		.as_array()?
		.iter()
		.enumerate()
	{
		let Some(scaling) = entry.get("scaling").and_then(|s| s.as_object()) else {
			continue;
		};
		for field in FIELDS.into_iter().filter(|f| scaling.contains_key(*f)) {
			violations.push(Violation::new(
				Rule::WorkQueues,
				"person_sets_max_concurrency",
				format!("/load_balancing/{i}/scaling/{field}"),
				"A person sets max_concurrency through the queue limit control; omit it from the Topology document.",
			));
		}
	}
	(!violations.is_empty()).then_some(violations)
}

pub fn parse(input: &str, host: &Support<'_>) -> Result<Topology, Vec<Violation>> {
	let doc = decode(input)?;
	let mut check = form(&doc, host, ValidationMode::Admission);
	if check.errors.iter().all(|v| v.rule != Rule::Form) {
		structure(&doc, &mut check);
	}
	if check.errors.is_empty() {
		Ok(doc)
	} else {
		Err(check.errors)
	}
}

#[derive(Default)]
pub(super) struct Check<'a> {
	pub mode: ValidationMode,
	pub kinds: BTreeMap<&'a str, ParticipantKind>,
	pub errors: Vec<Violation>,
}

impl<'a> Check<'a> {
	pub fn error(
		&mut self,
		rule: Rule,
		code: &'static str,
		path: impl Into<String>,
		message: impl Into<String>,
	) {
		self.errors.push(Violation::new(rule, code, path, message));
	}
	fn unsupported(&mut self, name: &str, allowed: impl Iterator<Item = &'static str>, path: &str) {
		let supported = allowed.collect::<Vec<_>>().join(", ");
		self.error(
			Rule::Form,
			"not_supported_yet",
			path,
			format!("{name} is not supported yet. This host supports [{supported}]."),
		);
	}
	pub fn why(&mut self, why: &str, path: String) {
		if why.trim().is_empty() || why.chars().count() > 500 {
			self.error(
				Rule::Form,
				"why_length",
				path,
				"Give a reason in 1 to 500 characters, including some non-whitespace text.",
			);
		}
	}
	fn reference(&mut self, name: &str, path: String) {
		if !self.kinds.contains_key(name) {
			self.error(
				Rule::Form,
				"unknown_participant",
				path,
				format!("No Participant has ID {name:?}. Use a declared Participant ID."),
			);
		}
	}
	fn names(&mut self, names: &[String], path: &str) {
		for (i, name) in names.iter().enumerate() {
			self.reference(name, format!("{path}/{i}"));
		}
	}
	fn pairs(&mut self, pairs: &[Pair], path: &str) {
		for (i, pair) in pairs.iter().enumerate() {
			self.names(pair, &format!("{path}/{i}"));
		}
	}
	fn rounds(&mut self, count: u64, path: String, max: u64) {
		if count == 0 {
			self.error(
				Rule::Rounds,
				"round_count",
				path,
				"Use an integer number of rounds of at least 1.",
			);
		} else if count > max {
			self.error(
				Rule::Rounds,
				"rounds_above_cap",
				path,
				format!(
					"A person sets the maximum rounds; lower rounds to {max} or ask them to raise the cap."
				),
			);
		}
	}
	fn wake(&mut self, wake: &Wake, path: &str) {
		if let Wake::Moderator(id) = wake {
			self.reference(id, format!("{path}/moderator"));
		}
	}
	fn queue_name(&mut self, queue: &str, path: String) {
		if !super::work_queue::valid_queue_name(queue) {
			self.error(
				Rule::WorkQueues,
				"invalid_queue_name",
				path,
				"Use a lowercase Work Queue identifier matching ^[a-z][a-z0-9_-]{0,63}$.",
			);
		}
	}
}

pub fn validate(doc: &Topology, host: &Support<'_>) -> Vec<Violation> {
	validate_with_mode(doc, host, ValidationMode::Admission)
}

/// Validate a historical `TopologyApplied` Journal event without enforcing
/// admission-only External Agent restrictions introduced after it was recorded (ADR 0252).
pub fn validate_for_replay(doc: &Topology, host: &Support<'_>) -> Vec<Violation> {
	validate_with_mode(doc, host, ValidationMode::Replay)
}

pub fn validate_with_mode(
	doc: &Topology,
	host: &Support<'_>,
	mode: ValidationMode,
) -> Vec<Violation> {
	let mut c = form(doc, host, mode);
	structure(doc, &mut c);
	c.errors
}

fn form<'a>(doc: &'a Topology, host: &Support<'_>, mode: ValidationMode) -> Check<'a> {
	let mut c = Check {
		mode,
		..Check::default()
	};
	let mut ids = BTreeSet::new();
	for (i, p) in doc.participants.iter().enumerate() {
		let path = format!("/participants/{i}");
		if !ids.insert(p.id()) {
			c.error(
				Rule::Form,
				"duplicate_id",
				format!("{path}/id"),
				"Give each Participant and Thread a unique ID.",
			);
		}
		c.kinds.insert(p.id(), p.kind());
		if !host.participants.contains(&p.kind()) {
			c.unsupported(
				p.kind().name(),
				host.participants.iter().map(|kind| kind.name()),
				&path,
			);
		}
		c.why(p.why(), format!("{path}/why"));
		if p.model().is_some() && p.kind() != ParticipantKind::Agent {
			c.error(
				Rule::Models,
				"model_not_applicable",
				format!("{path}/model"),
				"Only an Agent seat whose Agent names no model may choose one.",
			);
		}
	}
	c.why(&doc.why_entry_exit, "/why_entry_exit".into());
	c.names(&doc.entry_points, "/entry_points");
	c.names(&doc.exit_points, "/exit_points");
	let mut lb_queues = BTreeSet::new();
	let mut queued_members = BTreeMap::new();
	for (i, lb) in doc.load_balancing.iter().enumerate() {
		let path = format!("/load_balancing/{i}");
		if mode == ValidationMode::Admission {
			if lb.acceptance.as_ref().is_some_and(|r| r.require_evidence) {
				c.error(
                    Rule::WorkQueues,
                    "require_evidence_retired",
                    format!("{path}/acceptance/require_evidence"),
                    "Keep recipients without require_evidence. Recipients can use queue_delivery_ask for missing work.",
                );
			}
			let mut refuse = |path: String| {
				c.error(
					Rule::WorkQueues,
					"evidence_requirements_retired",
					path,
					super::evidence::RETIRED,
				)
			};
			if !lb.evidence_requirements.is_empty() {
				refuse(format!("{path}/evidence_requirements"));
			}
			if let Some(super::QueueSource::Items { items }) = &lb.source {
				for (index, item) in items.iter().enumerate() {
					if matches!(item,super::QueueItemInput::Structured(spec) if !spec.evidence_requirements.is_empty())
					{
						refuse(format!("{path}/source/items/{index}/evidence_requirements"));
					}
				}
			}
		}
		c.queue_name(&lb.queue, format!("{path}/queue"));
		if !lb_queues.insert(lb.queue.as_str()) {
			c.error(
				Rule::WorkQueues,
				"duplicate_load_balancing_queue",
				format!("{path}/queue"),
				format!("Duplicate load_balancing entry for queue {:?}.", lb.queue),
			);
		}
		for (j, member) in lb.members.iter().enumerate() {
			let path = format!("{path}/members/{j}");
			if !c.kinds.contains_key(member.as_str()) {
				c.error(
					Rule::WorkQueues,
					"unknown_queue_member",
					&path,
					format!("No Participant has ID {member:?}. Use a declared Participant ID."),
				);
			}
			// Every member needs a local Participant Task per item, which a Node
			// cannot have (ADR 0260).
			if c.kinds.get(member.as_str()) == Some(&ParticipantKind::Node) {
				c.error(
					Rule::WorkQueues,
					"node_queue_member",
					&path,
					format!(
						"{member:?} is a Node and cannot work inside a Work Queue. Keep it outside the queue and ask it or pass to it from a member."
					),
				);
			}
			let owner = queued_members.entry(member).or_insert(i);
			if *owner != i {
				c.error(
					Rule::WorkQueues,
					"nested_work_queue",
					path,
					"Keep Work Queue member sets disjoint.",
				);
			}
		}

		if let Some(required) = &lb.acceptance {
			let mut seen = BTreeSet::new();
			if required.recipients.is_empty()
				|| required.recipients.iter().any(|id| {
					!seen.insert(id)
						|| lb.members.contains(id)
						|| !doc.threads.iter().any(|link| {
							link.pass.iter().any(|pair| {
								&pair[1] == id
									&& lb.members.contains(&pair[0])
									&& !link.back.iter().any(|b| b.pair == *pair)
							})
						})
				}) {
				c.error(
					Rule::WorkQueues,
					"invalid_acceptance_recipient",
					format!("{path}/acceptance/recipients"),
					"Name distinct recipients of forward Passes leaving this Work Queue.",
				);
			}
		}
		c.why(&lb.why, format!("{path}/why"));
		if lb.completion_criteria.trim().is_empty() || lb.completion_criteria.chars().count() > 500
		{
			c.error(
				Rule::WorkQueues,
				"completion_criteria_length",
				format!("{path}/completion_criteria"),
				"State what done means for an item of this queue in 1 to 500 characters, including some non-whitespace text.",
			);
		}
		super::evidence::validate_queue_form(lb, &path, &c.kinds, &mut c.errors);
		if lb
			.fold_verification
			.as_ref()
			.is_some_and(|policy| !policy.is_valid())
		{
			c.error(
				Rule::WorkQueues,
				"invalid_fold_verification",
				format!("{path}/fold_verification"),
				"Provide a non-empty command or integration_criteria for fold_verification.",
			);
		}
		if let Some(source) = &lb.source {
			match source {
				QueueSource::Items { items } => {
					if items.is_empty() {
						c.error(
							Rule::WorkQueues,
							"empty_queue_source",
							format!("{path}/source/items"),
							"Provide at least one item in source.items.",
						);
					}
					let mut seen_ids = BTreeSet::new();
					for (j, item) in items.iter().enumerate() {
						match item {
							QueueItemInput::Shorthand(s) => {
								if s.trim().is_empty() {
									c.error(
										Rule::WorkQueues,
										"empty_queue_item",
										format!("{path}/source/items/{j}"),
										"Queue item values must not be blank.",
									);
								}
							}
							QueueItemInput::Structured(spec) => {
								if !super::work_queue::valid_item_id(&spec.item_id) {
									c.error(
										Rule::WorkQueues,
										"invalid_item_id",
										format!("{path}/source/items/{j}/item_id"),
										"Use a path-safe item_id without slashes or traversal segments.",
									);
								} else if !seen_ids.insert(spec.item_id.as_str()) {
									c.error(
										Rule::WorkQueues,
										"duplicate_item_id",
										format!("{path}/source/items/{j}/item_id"),
										"Use unique item_id values within a Work Queue source.",
									);
								}
								if spec.instruction.trim().is_empty() {
									c.error(
										Rule::WorkQueues,
										"empty_item_instruction",
										format!("{path}/source/items/{j}/instruction"),
										"Provide non-blank Task instructions for each structured item.",
									);
								}
							}
						}
					}
				}
				QueueSource::ManifestPath { manifest_path } => {
					if manifest_path.trim().is_empty() {
						c.error(
							Rule::WorkQueues,
							"empty_queue_source",
							format!("{path}/source/manifest_path"),
							"Provide a non-blank manifest_path.",
						);
					}
				}
				QueueSource::Glob { glob } => {
					if glob.trim().is_empty() {
						c.error(
							Rule::WorkQueues,
							"empty_queue_source",
							format!("{path}/source/glob"),
							"Provide a non-blank glob pattern.",
						);
					}
				}
			}
		}
	}
	let mut back_pairs = BTreeSet::new();
	for (i, t) in doc.threads.iter().enumerate() {
		let path = format!("/threads/{i}");
		if !ids.insert(&t.id) {
			c.error(
				Rule::Form,
				"duplicate_id",
				format!("{path}/id"),
				"Give each Participant and Thread a unique ID.",
			);
		}
		let members: BTreeSet<_> = t.participants.iter().collect();
		if members.len() < 2
			&& t.wake.is_none()
			&& !(members.len() == 1
				&& t.ask.is_empty()
				&& !t.pass.is_empty()
				&& t.pass.iter().all(|[a, b]| a == b && members.contains(a)))
		{
			c.error(
				Rule::Form,
				"thread_size",
				format!("{path}/participants"),
				"Name two distinct Participants, or use a board with at least three.",
			);
		}
		for (j, p) in t.writers.iter().enumerate() {
			if !members.contains(p) {
				c.error(
					Rule::Form,
					"outside_thread",
					format!("{path}/writers/{j}"),
					"Choose a writer from this Thread's Participants.",
				);
			}
		}
		for (key, pairs) in [("ask", &t.ask), ("pass", &t.pass)] {
			for (j, [from, to]) in pairs.iter().enumerate() {
				let p = format!("{path}/{key}/{j}");
				for (k, id) in [from, to].into_iter().enumerate() {
					if !members.contains(id) {
						c.error(
							Rule::Form,
							"outside_thread",
							format!("{p}/{k}"),
							"Choose both endpoints from this Thread's Participants.",
						);
					}
				}
			}
		}
		let pass_pairs: BTreeSet<_> = t.pass.iter().collect();
		for (j, back) in t.back.iter().enumerate() {
			let path = format!("{path}/back/{j}");
			if !pass_pairs.contains(&back.pair) {
				c.error(
					Rule::Cycles,
					"back_not_a_pass",
					format!("{path}/pair"),
					"Declare this pair in the same Thread's pass list.",
				);
			}
			if !back_pairs.insert(&back.pair) {
				c.error(
					Rule::Cycles,
					"duplicate_back",
					format!("{path}/pair"),
					"Declare each Back Pass pair only once in the Topology.",
				);
			}
			match back.rounds {
				Some(rounds) => c.rounds(rounds, format!("{path}/rounds"), host.max_rounds),
				None if back.control == Some(LoopControl::Fixed) => c.errors.push(
					super::form::unbounded_without_break(format!("{path}/control")),
				),
				None => {}
			}
		}

		c.why(&t.why, format!("{path}/why"));
		c.names(&t.participants, &format!("{path}/participants"));
		c.names(&t.writers, &format!("{path}/writers"));
		c.pairs(&t.ask, &format!("{path}/ask"));
		c.pairs(&t.pass, &format!("{path}/pass"));
		if let Some(wake) = &t.wake {
			c.wake(wake, &format!("{path}/wake"));
		}
	}
	super::duties::form(doc, host.open_duties, &mut ids, &mut c);
	c
}
fn structure(doc: &Topology, c: &mut Check<'_>) {
	for (key, points) in [
		("entry_points", &doc.entry_points),
		("exit_points", &doc.exit_points),
	] {
		let path = format!("/{key}");
		if points.is_empty() {
			c.error(
				Rule::EntryExit,
				"empty_points",
				&path,
				"Name at least one work Participant here.",
			);
		}
		for (i, p) in points.iter().enumerate() {
			if c.kinds.get(p.as_str()) == Some(&ParticipantKind::Person) {
				c.error(
					Rule::EntryExit,
					"person_point",
					format!("{path}/{i}"),
					"Choose an Agent or Node. People receive only questions and approvals.",
				);
			}
		}
	}
	relations::check(doc, c);
	super::evidence::check_topology(doc, &c.kinds, c.mode, &mut c.errors);
}
