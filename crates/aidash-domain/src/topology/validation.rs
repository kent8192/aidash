pub(super) mod expansion;
use super::{document::*, relations};
use expansion::Expansion;
use schemars::JsonSchema;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

pub const MAX_DOCUMENT_BYTES: usize = 256 * 1024;

/// A host advertises its vocabulary independently of document decoding.
pub struct Support<'a> {
	pub operators: &'a [Operator],
	pub participants: &'a [ParticipantKind],
	/// The person-owned ceiling on a `ring` or `loop`'s `rounds` (ADR 0193).
	/// A host reads the Tenant's execution setting, so the Conductor never
	/// chooses an unbounded repetition.
	pub max_rounds: u64,
}

/// The rounds ceiling a Tenant uses until a person sets another one.
pub const DEFAULT_MAX_ROUNDS: u64 = 32;
/// The highest rounds ceiling a person may set.
pub const MAX_ROUNDS_LIMIT: u64 = 1000;

pub const STAGE_ONE: Support<'static> = Support {
	operators: &[Operator::One],
	participants: &[ParticipantKind::Agent],
	max_rounds: DEFAULT_MAX_ROUNDS,
};

/// Stage 2 enables two-party Agent links for asking and passing.
pub const STAGE_TWO: Support<'static> = Support {
	operators: &[Operator::One, Operator::Star, Operator::Chain],
	..STAGE_ONE
};

pub const STAGE_THREE: Support<'static> = Support {
	max_rounds: DEFAULT_MAX_ROUNDS,
	operators: &[
		Operator::One,
		Operator::Chain,
		Operator::Star,
		Operator::Tree,
		Operator::Ring,
		Operator::Mesh,
		Operator::Board,
		Operator::Series,
		Operator::Parallel,
		Operator::Substitute,
		Operator::Loop,
		Operator::Overlay,
		Operator::Queue,
	],
	participants: &[
		ParticipantKind::Agent,
		ParticipantKind::ExternalAgent,
		ParticipantKind::Person,
		ParticipantKind::Node,
	],
};

/// Every shape and composition, with only the Agent Participant kind. The
/// Conductor advertises this until people, other Nodes and draft Agents turn
/// on with lane G.
pub const STAGE_THREE_AGENTS: Support<'static> = Support {
	operators: STAGE_THREE.operators,
	participants: STAGE_ONE.participants,
	max_rounds: DEFAULT_MAX_ROUNDS,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
	Form,
	EntryExit,
	Reachability,
	Carriers,
	Cycles,
	Expansion,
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
	if let Some(violations) = person_limit(input) {
		return Err(violations);
	}
	if let Some(violations) = standalone_queue(input) {
		return Err(violations);
	}
	serde_json::from_str(input).map_err(|e| super::form::errors(input, e))
}

/// A Work Queue is not a shape (#1397). The schema would only say "choose one
/// of the alternatives", so name the two places a queue may go instead.
fn standalone_queue(input: &str) -> Option<Vec<Violation>> {
	use serde_json::Value;
	fn walk(shape: &Value, path: String, out: &mut Vec<Violation>) {
		let Some(object) = shape.as_object() else {
			return;
		};
		if object.contains_key("queue") || object.contains_key("body") {
			out.push(Violation::new(
				Rule::WorkQueues,
				"queue_not_a_shape",
				path,
				super::document::QUEUE_IS_NOT_A_SHAPE,
			));
			return;
		}
		let each = |list: &Value, at: &str, out: &mut Vec<Violation>| {
			for (i, part) in list.as_array().into_iter().flatten().enumerate() {
				walk(part, format!("{path}/{at}/{i}"), out);
			}
		};
		if let Some(parallel) = object.get("parallel") {
			match parallel.get("body") {
				Some(body) => walk(body, format!("{path}/parallel/body"), out),
				None => each(parallel, "parallel", out),
			}
		}
		each(object.get("series").unwrap_or(&Value::Null), "series", out);
		each(
			object.get("overlay").unwrap_or(&Value::Null),
			"overlay",
			out,
		);
		if let Some(substitute) = object.get("substitute") {
			for side in ["in", "with"] {
				if let Some(part) = substitute.get(side) {
					walk(part, format!("{path}/substitute/{side}"), out);
				}
			}
		}
		if let Some(body) = object.get("loop").and_then(|l| l.get("body")) {
			walk(body, format!("{path}/loop/body"), out);
		}
		let spokes = object.get("star").and_then(|s| s.get("spokes"));
		for (i, spoke) in spokes
			.and_then(Value::as_array)
			.into_iter()
			.flatten()
			.enumerate()
		{
			if let Some(body) = spoke.get("body") {
				walk(body, format!("{path}/star/spokes/{i}/body"), out);
			}
		}
	}
	if !input.contains("\"queue\"") {
		return None;
	}
	let document: Value = serde_json::from_str(input).ok()?;
	let mut violations = Vec::new();
	walk(document.get("shape")?, "/shape".into(), &mut violations);
	(!violations.is_empty()).then_some(violations)
}

/// The protective concurrency ceiling is a person's decision (ADR 0193), so
/// the Conductor's document never carries it. Name the person's control
/// instead of failing with a raw closed-format error: the Conductor must
/// learn what to do.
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

/// Admission runs the static stages in decision 32 order. Report every
/// violation of the failing stage before interpreting its output.
pub fn parse(input: &str, host: &Support<'_>) -> Result<Topology, Vec<Violation>> {
	let doc = decode(input)?;
	let mut check = form(&doc, host);
	if !check.errors.is_empty() {
		return Err(check.errors);
	}
	let expanded = compare(&doc, &mut check);
	// Some form and whole-structure checks need the recursive expansion
	// (for example disjoint parallel parts and the number of back pairs).
	for stage in [Rule::Form, Rule::Expansion, Rule::WorkQueues] {
		if check.errors.iter().any(|v| v.rule == stage) {
			check.errors.retain(|v| v.rule == stage);
			return Err(check.errors);
		}
	}
	structure(&doc, &expanded, &mut check);
	let errors = check.errors;
	if errors.is_empty() {
		Ok(doc)
	} else {
		Err(errors)
	}
}

#[derive(Default)]
pub(super) struct Check<'a> {
	pub kinds: BTreeMap<&'a str, ParticipantKind>,
	pub(super) slots: BTreeSet<&'a str>,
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
	fn why(&mut self, why: &str, path: String) {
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
		if !self.kinds.contains_key(name) && !self.slots.contains(name) {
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
				Rule::Form,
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
	fn shape(&mut self, shape: &'a Shape, path: &str, host: &Support<'_>) {
		self.why(shape.why(), format!("{path}/why"));
		let op = shape.operator();
		if !host.operators.contains(&op) {
			self.unsupported(op.name(), host.operators.iter().map(|op| op.name()), path);
		}
		match shape {
			Shape::One { one, .. } => self.reference(one, format!("{path}/one")),
			Shape::Chain { chain, .. } => {
				let path = format!("{path}/chain");
				self.names(chain, &path);
				if chain.is_empty() {
					self.error(
						Rule::Form,
						"empty_chain",
						path,
						"Name the stages of the chain in order so it has a first and last Participant.",
					);
				}
			}
			Shape::Star { star, .. } => {
				self.reference(&star.hub, format!("{path}/star/hub"));
				for (i, spoke) in star.spokes.iter().enumerate() {
					let spoke_path = format!("{path}/star/spokes/{i}");
					match spoke {
						StarSpoke::Member(name) => self.reference(name, spoke_path),
						StarSpoke::Queued(q) => {
							if !host.operators.contains(&Operator::Queue) {
								self.unsupported(
									Operator::Queue.name(),
									host.operators.iter().map(|op| op.name()),
									&spoke_path,
								);
							}
							self.queue_name(&q.queue, format!("{spoke_path}/queue"));
							self.shape(&q.body, &format!("{spoke_path}/body"), host);
						}
					}
				}
			}
			Shape::Tree { tree, .. } => {
				self.reference(&tree.root, format!("{path}/tree/root"));
				for (parent, children) in &tree.children {
					let escaped = parent.replace('~', "~0").replace('/', "~1");
					let p = format!("{path}/tree/children/{escaped}");
					self.reference(parent, p.clone());
					self.names(children, &p);
				}
			}
			Shape::Ring { ring, .. } => {
				self.names(&ring.order, &format!("{path}/ring/order"));
				self.rounds(ring.rounds, format!("{path}/ring/rounds"), host.max_rounds);
			}
			Shape::Mesh { mesh, .. } => {
				self.names(&mesh.members, &format!("{path}/mesh/members"));
				for (key, points) in [
					("entry_points", &mesh.entry_points),
					("exit_points", &mesh.exit_points),
				] {
					if let Some(points) = points {
						self.names(points, &format!("{path}/mesh/{key}"));
					}
				}
				if let Some(pairs) = &mesh.pairs {
					self.pairs(pairs, &format!("{path}/mesh/pairs"));
				}
			}
			Shape::Board { board, .. } => {
				self.names(&board.members, &format!("{path}/board/members"));
				for (key, points) in [
					("entry_points", &board.entry_points),
					("exit_points", &board.exit_points),
				] {
					if let Some(points) = points {
						self.names(points, &format!("{path}/board/{key}"));
					}
				}
				self.wake(&board.wake, &format!("{path}/board/wake"));
			}
			Shape::Series { series, .. } => {
				if series.len() < 2 {
					self.error(
						Rule::Form,
						"composition_arity",
						format!("{path}/series"),
						"List at least two parts in this composition.",
					);
				}
				for (i, child) in series.iter().enumerate() {
					self.shape(child, &format!("{path}/series/{i}"), host);
				}
			}
			Shape::Parallel { parallel, .. } => match parallel {
				ParallelSpec::Parts(parts) => {
					if parts.len() < 2 {
						self.error(
							Rule::Form,
							"composition_arity",
							format!("{path}/parallel"),
							"List at least two parts in a non-queued parallel composition, or use { queue, body }.",
						);
					}
					for (i, child) in parts.iter().enumerate() {
						self.shape(child, &format!("{path}/parallel/{i}"), host);
					}
				}
				ParallelSpec::Queued(q) => {
					if !host.operators.contains(&Operator::Queue) {
						self.unsupported(
							Operator::Queue.name(),
							host.operators.iter().map(|op| op.name()),
							&format!("{path}/parallel"),
						);
					}
					self.queue_name(&q.queue, format!("{path}/parallel/queue"));
					self.shape(&q.body, &format!("{path}/parallel/body"), host);
				}
			},
			Shape::Overlay { overlay, .. } => {
				for (i, child) in overlay.iter().enumerate() {
					self.shape(child, &format!("{path}/overlay/{i}"), host);
				}
			}
			Shape::Substitute { substitute, .. } => {
				let introduced = self.slots.insert(&substitute.replace);
				self.shape(&substitute.r#in, &format!("{path}/substitute/in"), host);
				if introduced {
					self.slots.remove(substitute.replace.as_str());
				}
				self.shape(&substitute.with, &format!("{path}/substitute/with"), host);
			}
			Shape::Loop { r#loop: body, .. } => {
				self.rounds(body.rounds, format!("{path}/loop/rounds"), host.max_rounds);
				self.shape(&body.body, &format!("{path}/loop/body"), host);
			}
		}
	}
}

/// Collect every static diagnostic on a typed document, including independent
/// violations in different stages. Use `parse` for staged admission.
pub fn validate(doc: &Topology, host: &Support<'_>) -> Vec<Violation> {
	let mut c = form(doc, host);
	let expanded = compare(doc, &mut c);
	structure(doc, &expanded, &mut c);
	c.errors
}

fn form<'a>(doc: &'a Topology, host: &Support<'_>) -> Check<'a> {
	let mut c = Check::default();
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
	c.shape(&doc.shape, "/shape", host);
	c.names(&doc.entry_points, "/entry_points");
	c.names(&doc.exit_points, "/exit_points");
	let mut lb_queues = BTreeSet::new();
	for (i, lb) in doc.load_balancing.iter().enumerate() {
		let path = format!("/load_balancing/{i}");
		c.queue_name(&lb.queue, format!("{path}/queue"));
		if !lb_queues.insert(lb.queue.as_str()) {
			c.error(
				Rule::WorkQueues,
				"duplicate_load_balancing_queue",
				format!("{path}/queue"),
				format!("Duplicate load_balancing entry for queue {:?}.", lb.queue),
			);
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
		c.why(&t.why, format!("{path}/why"));
		c.names(&t.participants, &format!("{path}/participants"));
		c.names(&t.writers, &format!("{path}/writers"));
		c.pairs(&t.ask, &format!("{path}/ask"));
		c.pairs(&t.pass, &format!("{path}/pass"));
		if let Some(wake) = &t.wake {
			c.wake(wake, &format!("{path}/wake"));
		}
	}
	c
}
fn structure(doc: &Topology, expanded: &Expansion, c: &mut Check<'_>) {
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
	relations::check(doc, expanded, c);
}
fn compare<'a>(doc: &'a Topology, c: &mut Check<'_>) -> Expansion<'a> {
	let expanded = expansion::expand(doc, c);
	expanded.compare(doc, c);
	expanded
}

#[cfg(test)]
#[test]
fn every_missing_thread_has_its_own_complete_repair() {
	use serde_json::{Value, json};
	let doc:Topology=serde_json::from_value(json!({"participants":[],"shape":{"one":"a","why":"x"},"threads":[],"entry_points":[],"exit_points":[],"why_entry_exit":"x"})).unwrap();
	let threads:Vec<Thread>=serde_json::from_value(json!([
        {"id":"a-b","participants":["a","b"],"writers":["b","a"],"ask":[["a","b"]],"pass":[],"why":"x"},
        {"id":"board","participants":["b","c","d"],"writers":["b"],"ask":[],"pass":[["b","d"]],"wake":{"moderator":"b"},"why":"x"}
    ])).unwrap();
	let expected = Expansion::from_threads(&threads, None);
	let mut check = Check::default();
	expected.compare(&doc, &mut check);
	let repairs: Vec<Value> = check
		.errors
		.iter()
		.map(|v| {
			assert_eq!(
				(v.rule, v.code, v.path.as_str()),
				(Rule::Expansion, "missing_thread", "/threads")
			);
			serde_json::from_str(v.message.split_once(": ").unwrap().1).unwrap()
		})
		.collect();
	assert_eq!(
		repairs,
		vec![
			json!({"participants":["a","b"],"writers":["a","b"],"ask":[["a","b"]],"pass":[]}),
			json!({"participants":["b","c","d"],"writers":["b"],"ask":[],"pass":[["b","d"]],"wake":{"moderator":"b"}})
		]
	);
}
