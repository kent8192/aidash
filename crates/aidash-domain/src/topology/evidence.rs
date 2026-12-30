//! Structured Evidence Requirements for Work Queue items (ADR 0211, #1558).

use super::{
	LoadBalancing, LoopControl, ParticipantKind, QueueItemSpec, Topology, Violation,
	document::QueueSource,
	team,
	validation::{Rule, ValidationMode},
};
use crate::{media::MediaSourceRef, registry::rules::validate_path};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

#[derive(
	Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(untagged)]
pub enum QueueItemInputValue {
	Media(MediaSourceRef),
	Text(String),
}

#[derive(
	Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
pub enum EvidenceSource {
	#[serde(rename = "$input")]
	Input,
	#[serde(untagged)]
	Bound(MediaSourceRef),
	#[serde(untagged)]
	#[schemars(skip)]
	LegacyUnqualified(String),
}
impl EvidenceSource {
	pub fn bound(&self) -> Option<&MediaSourceRef> {
		if let Self::Bound(m) = self {
			Some(m)
		} else {
			None
		}
	}
}
#[derive(
	Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum HandoffOperation {
	Ask,
	Pass,
	BackPass,
	WorkReturn,
}

/// Maximum number of structured evidence requirements allowed per queue or item.
pub const MAX_EVIDENCE_REQUIREMENTS: usize = 64;
/// Maximum character length of a required command string.
pub const MAX_COMMAND_CHARS: usize = 2_000;
/// Maximum character length of a referenced Participant ID.
pub const MAX_PARTICIPANT_ID_CHARS: usize = 256;
/// Maximum number of distinct readers in one [`EvidenceRequirement::IndependentReading`].
pub const MAX_INDEPENDENT_READERS: usize = 64;

/// A structured, verifiable requirement checked against Aidash-observed records
/// for a Work Queue item (ADR 0211).
#[derive(
	Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum EvidenceRequirement {
	/// A required output file path, optionally attributed to a specific Participant.
	File {
		#[schemars(length(min = 1, max = 1024))]
		path: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		#[schemars(length(min = 1, max = 256))]
		participant: Option<String>,
	},
	/// A verified read-back of the submitted file version.
	ReadBack {
		#[schemars(length(min = 1, max = 1024))]
		path: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		#[schemars(length(min = 1, max = 256))]
		participant: Option<String>,
	},
	/// A shell command whose latest eligible run must succeed.
	Command {
		#[schemars(length(min = 1, max = 2000))]
		command: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		#[schemars(length(min = 1, max = 256))]
		participant: Option<String>,
	},
	/// An accepted model request carrying the exact source page as an image.
	PageImage {
		source: EvidenceSource,
		#[schemars(range(min = 1))]
		page: u32,
		#[schemars(length(min = 1, max = 256))]
		participant: String,
	},
	/// Isolated first readings of the same source page by distinct Participants.
	IndependentReading {
		source: EvidenceSource,
		#[schemars(range(min = 1))]
		page: u32,
		#[schemars(length(min = 2, max = 64))]
		participants: Vec<String>,
	},
	/// A declared Ask, Return, or Pass handoff recorded on this item's route.
	Handoff {
		#[schemars(length(min = 1, max = 256))]
		from: String,
		#[schemars(length(min = 1, max = 256))]
		to: String,
		operation: HandoffOperation,
	},
}

#[derive(PartialEq, Eq, Hash)]
enum DedupKey<'a> {
	File(&'a str, Option<&'a str>),
	ReadBack(&'a str, Option<&'a str>),
	Command(&'a str, Option<&'a str>),
	PageImage(&'a EvidenceSource, u32, &'a str),
	IndependentReading(&'a EvidenceSource, u32, BTreeSet<&'a str>),
	Handoff(&'a str, &'a str, &'a HandoffOperation),
}

impl EvidenceRequirement {
	/// Seats whose evidence needs a delivered page image rather than extracted text.
	pub fn page_image_readers(&self) -> &[String] {
		match self {
			Self::PageImage { participant, .. } => std::slice::from_ref(participant),
			Self::IndependentReading { participants, .. } => participants,
			_ => &[],
		}
	}

	fn dedup_key(&self) -> DedupKey<'_> {
		match self {
			Self::File { path, participant } => DedupKey::File(path, participant.as_deref()),
			Self::ReadBack { path, participant } => {
				DedupKey::ReadBack(path, participant.as_deref())
			}
			Self::Command {
				command,
				participant,
			} => DedupKey::Command(command.trim(), participant.as_deref()),
			Self::PageImage {
				source,
				page,
				participant,
			} => DedupKey::PageImage(source, *page, participant),
			Self::IndependentReading {
				source,
				page,
				participants,
			} => DedupKey::IndependentReading(
				source,
				*page,
				participants.iter().map(String::as_str).collect(),
			),
			Self::Handoff {
				from,
				to,
				operation,
			} => DedupKey::Handoff(from, to, operation),
		}
	}
}

/// Keep the first occurrence after binding each item selector.
pub(super) fn deduplicate(requirements: &[EvidenceRequirement]) -> Vec<EvidenceRequirement> {
	let mut seen = HashSet::new();
	requirements
		.iter()
		.filter(|req| seen.insert(req.dedup_key()))
		.cloned()
		.collect()
}

/// Validate a queue's `evidence_requirements` and its authored `source.items`
/// field-level bounds and declared Participant references during `form` checks.
pub(super) fn validate_queue_form(
	lb: &LoadBalancing,
	queue_path: &str,
	kinds: &BTreeMap<&str, ParticipantKind>,
	errors: &mut Vec<Violation>,
) {
	validate_list_form(
		&lb.evidence_requirements,
		&format!("{queue_path}/evidence_requirements"),
		kinds,
		errors,
	);
	if let Some(QueueSource::Items { items }) = &lb.source {
		for (j, item) in items.iter().enumerate() {
			let normalized = super::work_queue::normalize_item(item, j);
			let spec = &normalized;
			let item_evidence_path = format!("{queue_path}/source/items/{j}/evidence_requirements");
			validate_list_form(
				&spec.evidence_requirements,
				&item_evidence_path,
				kinds,
				errors,
			);
			let combined = match lb.effective_evidence(spec) {
				Ok(v) => v,
				Err(message) => {
					errors.push(Violation::new(
						Rule::WorkQueues,
						"invalid_evidence_input",
						item_evidence_path,
						message,
					));
					continue;
				}
			};
			if combined.len() > MAX_EVIDENCE_REQUIREMENTS {
				errors.push(Violation::new(
						Rule::WorkQueues,
						"too_many_evidence_requirements",
						item_evidence_path,
						format!(
							"Combine at most {MAX_EVIDENCE_REQUIREMENTS} distinct evidence requirements across a queue and item."
						),
					));
			}
		}
	}
}

/// Validate structural queue membership, declared routes, and guaranteed
/// independent-reader reachability across all Topology queues.
pub(super) fn check_topology(
	doc: &Topology,
	kinds: &BTreeMap<&str, ParticipantKind>,
	mode: ValidationMode,
	errors: &mut Vec<Violation>,
) {
	let all_queue_members: BTreeSet<&str> = doc
		.load_balancing
		.iter()
		.flat_map(|lb| lb.members.iter().map(String::as_str))
		.collect();
	for (i, lb) in doc.load_balancing.iter().enumerate() {
		let queue_path = format!("/load_balancing/{i}");
		let ctx = QueueContext::new(doc, lb, kinds, &all_queue_members, mode);
		validate_list_structure(
			&lb.evidence_requirements,
			&format!("{queue_path}/evidence_requirements"),
			&ctx,
			errors,
		);
		if let Some(QueueSource::Items { items }) = &lb.source {
			for (j, item) in items.iter().enumerate() {
				if let super::QueueItemInput::Structured(spec) = item {
					validate_list_structure(
						&spec.evidence_requirements,
						&format!("{queue_path}/source/items/{j}/evidence_requirements"),
						&ctx,
						errors,
					);
				}
			}
		}
	}
}

/// Validate effective evidence requirements for a single item in `lb` against `doc`.
pub(super) const RETIRED: &str = "Remove evidence_requirements. Describe the intended result in written completion_criteria and use parallel Topology branches and joins for independent work.";

/// New items use [`ValidationMode::Admission`]. Items already stored in a queue
/// use [`ValidationMode::Replay`], so a rule added later cannot reject them.
pub(super) fn validate_item_evidence(
	lb: &LoadBalancing,
	doc: &Topology,
	spec: &QueueItemSpec,
	mode: ValidationMode,
) -> Result<(), String> {
	if mode == ValidationMode::Admission {
		if !spec.evidence_requirements.is_empty() {
			return Err(format!(
				"evidence_requirements_retired at /spec/evidence_requirements. {RETIRED}"
			));
		}
		// The queue may itself be a legacy pin. Only the item is being authored.
		return Ok(());
	}
	let kinds: BTreeMap<&str, ParticipantKind> = doc
		.participants
		.iter()
		.map(|p| (p.id(), p.kind()))
		.collect();
	let mut errors = Vec::new();
	let effective = lb.effective_evidence(spec)?;
	if effective.len() > MAX_EVIDENCE_REQUIREMENTS {
		return Err(format!(
			"Combine at most {MAX_EVIDENCE_REQUIREMENTS} distinct evidence requirements across a queue and item."
		));
	}
	validate_list_form(
		&lb.evidence_requirements,
		"/evidence_requirements",
		&kinds,
		&mut errors,
	);
	validate_list_form(
		&spec.evidence_requirements,
		"/spec/evidence_requirements",
		&kinds,
		&mut errors,
	);
	if let Some(err) = errors.first() {
		return Err(err.message.clone());
	}
	let all_queue_members: BTreeSet<&str> = doc
		.load_balancing
		.iter()
		.flat_map(|entry| entry.members.iter().map(String::as_str))
		.collect();
	let ctx = QueueContext::new(doc, lb, &kinds, &all_queue_members, mode);
	validate_list_structure(
		&lb.evidence_requirements,
		"/evidence_requirements",
		&ctx,
		&mut errors,
	);
	validate_list_structure(
		&spec.evidence_requirements,
		"/spec/evidence_requirements",
		&ctx,
		&mut errors,
	);
	if let Some(err) = errors.into_iter().next() {
		return Err(err.message);
	}
	Ok(())
}

fn validate_list_form(
	requirements: &[EvidenceRequirement],
	list_path: &str,
	kinds: &BTreeMap<&str, ParticipantKind>,
	errors: &mut Vec<Violation>,
) {
	if !requirements.iter().any(|req| {
		matches!(
			req,
			EvidenceRequirement::PageImage {
				source: EvidenceSource::Input,
				..
			} | EvidenceRequirement::IndependentReading {
				source: EvidenceSource::Input,
				..
			}
		)
	}) && deduplicate(requirements).len() > MAX_EVIDENCE_REQUIREMENTS
	{
		errors.push(Violation::new(
			Rule::WorkQueues,
			"too_many_evidence_requirements",
			list_path,
			format!("Declare at most {MAX_EVIDENCE_REQUIREMENTS} evidence requirements."),
		));
	}
	for (k, req) in requirements.iter().enumerate() {
		let base = format!("{list_path}/{k}");
		match req {
			EvidenceRequirement::File { path, participant }
			| EvidenceRequirement::ReadBack { path, participant } => {
				check_safe_path(path, &format!("{base}/path"), errors);
				if let Some(p) = participant {
					check_participant_id(p, &format!("{base}/participant"), kinds, errors);
				}
			}
			EvidenceRequirement::Command {
				command,
				participant,
			} => {
				check_command(command, &format!("{base}/command"), errors);
				if let Some(p) = participant {
					check_participant_id(p, &format!("{base}/participant"), kinds, errors);
				}
			}
			EvidenceRequirement::PageImage {
				source,
				page,
				participant,
			} => {
				match source {
					EvidenceSource::Bound(target) => {
						check_safe_path(target.location(), &format!("{base}/source"), errors)
					}
					EvidenceSource::Input => (),
					EvidenceSource::LegacyUnqualified(_) => errors.push(Violation::new(
						Rule::WorkQueues,
						"invalid_evidence_path",
						format!("{base}/source"),
						"Use a typed media source or $input.",
					)),
				}
				if *page == 0 {
					errors.push(Violation::new(
						Rule::WorkQueues,
						"invalid_evidence_page",
						format!("{base}/page"),
						"Use a one-based page number of at least 1.",
					));
				}
				check_participant_id(participant, &format!("{base}/participant"), kinds, errors);
			}
			EvidenceRequirement::IndependentReading {
				source,
				page,
				participants,
			} => {
				if matches!(source,EvidenceSource::Bound(m) if !matches!(m,MediaSourceRef::Drive{..}))
				{
					errors.push(Violation::new(Rule::WorkQueues,"unsupported_independent_source",format!("{base}/source"),"Use a Drive node and path for independent reading. Names alone cannot select a file_id or attachment_id."));
				}
				match source {
					EvidenceSource::Bound(target) => {
						check_safe_path(target.location(), &format!("{base}/source"), errors)
					}
					EvidenceSource::Input => (),
					EvidenceSource::LegacyUnqualified(_) => errors.push(Violation::new(
						Rule::WorkQueues,
						"invalid_evidence_path",
						format!("{base}/source"),
						"Use a typed media source or $input.",
					)),
				}
				if *page == 0 {
					errors.push(Violation::new(
						Rule::WorkQueues,
						"invalid_evidence_page",
						format!("{base}/page"),
						"Use a one-based page number of at least 1.",
					));
				}
				if participants.len() < 2 || participants.len() > MAX_INDEPENDENT_READERS {
					errors.push(Violation::new(
						Rule::WorkQueues,
						"invalid_independent_readers",
						format!("{base}/participants"),
						format!(
							"Specify between 2 and {MAX_INDEPENDENT_READERS} distinct Participants for independent reading."
						),
					));
				}
				let mut seen = BTreeSet::new();
				for (idx, p) in participants.iter().enumerate() {
					let p_path = format!("{base}/participants/{idx}");
					check_participant_id(p, &p_path, kinds, errors);
					if !seen.insert(p.as_str()) {
						errors.push(Violation::new(
							Rule::WorkQueues,
							"duplicate_independent_reader",
							p_path,
							format!(
								"Duplicate Participant {p:?} in independent reading; each reader must be distinct."
							),
						));
					}
				}
			}
			EvidenceRequirement::Handoff {
				from,
				to,
				operation: _,
			} => {
				check_participant_id(from, &format!("{base}/from"), kinds, errors);
				check_participant_id(to, &format!("{base}/to"), kinds, errors);
			}
		}
	}
}

fn check_safe_path(path: &str, pointer: &str, errors: &mut Vec<Violation>) {
	if path.trim() != path || validate_path(path).is_err() {
		errors.push(Violation::new(
			Rule::WorkQueues,
			"invalid_evidence_path",
			pointer,
			"Use a safe relative file path of at most 1024 bytes without leading/trailing whitespace, backslashes, control characters, or '.'/'..' segments.",
		));
	}
}

fn check_command(command: &str, pointer: &str, errors: &mut Vec<Violation>) {
	if command.trim().is_empty()
		|| command.chars().count() > MAX_COMMAND_CHARS
		|| command.chars().any(char::is_control)
	{
		errors.push(Violation::new(
			Rule::WorkQueues,
			"invalid_evidence_command",
			pointer,
			format!(
				"Provide a non-blank command of at most {MAX_COMMAND_CHARS} characters without control characters."
			),
		));
	}
}

fn check_participant_id(
	id: &str,
	pointer: &str,
	kinds: &BTreeMap<&str, ParticipantKind>,
	errors: &mut Vec<Violation>,
) {
	if id.trim().is_empty()
		|| id.trim() != id
		|| id.chars().count() > MAX_PARTICIPANT_ID_CHARS
		|| id.chars().any(char::is_control)
	{
		errors.push(Violation::new(
			Rule::WorkQueues,
			"invalid_evidence_participant",
			pointer,
			format!(
				"Use a valid Participant ID of 1 to {MAX_PARTICIPANT_ID_CHARS} characters without surrounding whitespace or control characters."
			),
		));
	} else if !kinds.contains_key(id) {
		errors.push(Violation::new(
			Rule::WorkQueues,
			"unknown_evidence_participant",
			pointer,
			format!("No Participant has ID {id:?}. Use a declared Participant ID."),
		));
	}
}

struct QueueContext<'a> {
	doc: &'a Topology,
	queue: &'a str,
	mode: ValidationMode,
	kinds: &'a BTreeMap<&'a str, ParticipantKind>,
	members: BTreeSet<&'a str>,
	/// The first route whose items can reach only External Agent seats.
	external_only_route: Option<String>,
	all_queue_members: &'a BTreeSet<&'a str>,
	/// Each entry origin is `(label, guaranteed_reachable_members_via_entry_and_forward_pass)`.
	origins: Vec<(String, BTreeSet<&'a str>)>,
	/// All members reachable from any origin via pass or ask inside the queue.
	reachable_any: BTreeSet<&'a str>,
}

impl<'a> QueueContext<'a> {
	fn new(
		doc: &'a Topology,
		lb: &'a LoadBalancing,
		kinds: &'a BTreeMap<&'a str, ParticipantKind>,
		all_queue_members: &'a BTreeSet<&'a str>,
		mode: ValidationMode,
	) -> Self {
		let members: BTreeSet<&str> = lb.members.iter().map(String::as_str).collect();
		let origins_entries = collect_origins(doc, lb, &members);
		let external_only = |seats: &BTreeSet<&str>| {
			!seats.is_empty()
				&& seats
					.iter()
					.all(|m| kinds.get(m) == Some(&ParticipantKind::ExternalAgent))
		};
		// Another route's Agent never sees the item, so each route counts alone.
		let external_only_route = if origins_entries.is_empty() {
			external_only(&members).then(|| "any route".into())
		} else {
			origins_entries
				.iter()
				.find(|(_, entries)| external_only(&reachable_pass_or_ask(doc, &members, entries)))
				.map(|(label, _)| label.clone())
		};
		let origins = origins_entries
			.iter()
			.map(|(label, entries)| {
				(
					label.clone(),
					reachable_forward_pass(doc, &members, entries),
				)
			})
			.collect();
		let all_entries: BTreeSet<&str> = origins_entries
			.iter()
			.flat_map(|(_, entries)| entries.iter().copied())
			.collect();
		let reachable_any = reachable_pass_or_ask(doc, &members, &all_entries);
		Self {
			doc,
			queue: &lb.queue,
			mode,
			kinds,
			members,
			external_only_route,
			all_queue_members,
			origins,
			reachable_any,
		}
	}
}

fn collect_origins<'a>(
	doc: &'a Topology,
	lb: &'a LoadBalancing,
	members: &BTreeSet<&'a str>,
) -> Vec<(String, BTreeSet<&'a str>)> {
	let mut origins = Vec::new();
	if lb.source.is_some() {
		let source_entries = team::source_entries(doc, &lb.queue);
		let entries: BTreeSet<&str> = members
			.iter()
			.copied()
			.filter(|m| source_entries.contains(*m))
			.collect();
		if !entries.is_empty() {
			origins.push(("source".into(), entries));
		}
	}
	let mut upstreams = BTreeSet::new();
	for thread in &doc.threads {
		for [from, to] in &thread.pass {
			if !members.contains(from.as_str())
				&& members.contains(to.as_str())
				&& thread.writers.iter().any(|w| w == from)
			{
				upstreams.insert(from.as_str());
			}
		}
	}
	for upstream in upstreams {
		let has_break_continue = doc.threads.iter().any(|thread| {
			thread.back.iter().any(|back| {
				back.pair[0] == upstream && back.control() == LoopControl::BreakContinue
			})
		});
		let mut all_targets = BTreeSet::new();
		let mut forward_targets = BTreeSet::new();
		let mut continue_targets = BTreeSet::new();
		for thread in &doc.threads {
			if !thread.writers.iter().any(|w| w == upstream) {
				continue;
			}
			for [from, to] in &thread.pass {
				if from == upstream && members.contains(to.as_str()) {
					all_targets.insert(to.as_str());
					match thread
						.back
						.iter()
						.find(|b| b.pair == [upstream, to.as_str()])
					{
						None => {
							forward_targets.insert(to.as_str());
						}
						Some(back) if back.control() == LoopControl::BreakContinue => {
							continue_targets.insert(to.as_str());
						}
						Some(_) => {}
					}
				}
			}
		}
		if has_break_continue {
			if !continue_targets.is_empty() {
				origins.push((format!("continue from {upstream:?}"), continue_targets));
			}
			if !forward_targets.is_empty() {
				origins.push((format!("break from {upstream:?}"), forward_targets));
			}
		} else {
			if !all_targets.is_empty() {
				origins.push((format!("pass from {upstream:?}"), all_targets.clone()));
			}
			// If fixed BackPass rounds exhaust, subsequent passes take only forward edges.
			if !forward_targets.is_empty() && forward_targets != all_targets {
				origins.push((format!("final pass from {upstream:?}"), forward_targets));
			}
		}
	}
	origins
}

fn reachable_forward_pass<'a>(
	doc: &'a Topology,
	members: &BTreeSet<&'a str>,
	entries: &BTreeSet<&'a str>,
) -> BTreeSet<&'a str> {
	let mut seen = entries.clone();
	let mut todo: VecDeque<&str> = entries.iter().copied().collect();
	while let Some(cur) = todo.pop_front() {
		for thread in &doc.threads {
			if !thread.writers.iter().any(|w| w == cur) {
				continue;
			}
			for [from, to] in &thread.pass {
				if from == cur && members.contains(to.as_str()) {
					let is_back = thread
						.back
						.iter()
						.any(|b| b.pair[0] == cur && b.pair[1] == *to);
					if !is_back && seen.insert(to.as_str()) {
						todo.push_back(to.as_str());
					}
				}
			}
		}
	}
	seen
}

fn reachable_pass_or_ask<'a>(
	doc: &'a Topology,
	members: &BTreeSet<&'a str>,
	entries: &BTreeSet<&'a str>,
) -> BTreeSet<&'a str> {
	let mut seen = entries.clone();
	let mut todo: VecDeque<&str> = entries.iter().copied().collect();
	while let Some(cur) = todo.pop_front() {
		for thread in &doc.threads {
			if !thread.writers.iter().any(|w| w == cur) {
				continue;
			}
			for [from, to] in thread.pass.iter().chain(thread.ask.iter()) {
				if from == cur && members.contains(to.as_str()) && seen.insert(to.as_str()) {
					todo.push_back(to.as_str());
				}
			}
		}
	}
	seen
}

fn validate_list_structure(
	requirements: &[EvidenceRequirement],
	list_path: &str,
	ctx: &QueueContext<'_>,
	errors: &mut Vec<Violation>,
) {
	for (k, req) in requirements.iter().enumerate() {
		let base = format!("{list_path}/{k}");
		match req {
			EvidenceRequirement::File {
				participant: Some(p),
				..
			} => {
				check_member_participant(p, &format!("{base}/participant"), ctx, errors);
			}
			EvidenceRequirement::ReadBack {
				participant: Some(p),
				..
			}
			| EvidenceRequirement::Command {
				participant: Some(p),
				..
			}
			| EvidenceRequirement::PageImage { participant: p, .. } => {
				check_member_participant(p, &format!("{base}/participant"), ctx, errors);
				if ctx.mode == ValidationMode::Admission
					&& ctx.kinds.get(p.as_str()) == Some(&ParticipantKind::ExternalAgent)
				{
					errors.push(Violation::new(
						Rule::WorkQueues,
						"external_agent_evidence_incompatible",
						format!("{base}/participant"),
						format!(
							"External Agent {p:?} cannot satisfy this Aidash-observed evidence requirement over ACP (ADR 0211, ADR 0252)."
						),
					));
				}
			}
			// The host reads the file back itself when no participant is named.
			EvidenceRequirement::ReadBack {
				participant: None, ..
			} => {}
			EvidenceRequirement::Command {
				participant: None, ..
			} => {
				if ctx.mode == ValidationMode::Admission
					&& let Some(route) = &ctx.external_only_route
				{
					errors.push(Violation::new(
						Rule::WorkQueues,
						"external_agent_evidence_incompatible",
						&base,
						format!(
							"Items that enter Work Queue {:?} by {route} reach only External Agent seats and cannot satisfy this Aidash-observed evidence requirement over ACP (ADR 0211, ADR 0252).",
							ctx.queue
						),
					));
				}
			}
			EvidenceRequirement::File {
				participant: None, ..
			} => {}
			EvidenceRequirement::IndependentReading { participants, .. } => {
				let mut all_members = true;
				for (idx, p) in participants.iter().enumerate() {
					let p_path = format!("{base}/participants/{idx}");
					if !check_member_participant(p, &p_path, ctx, errors) {
						all_members = false;
					}
					if ctx.mode == ValidationMode::Admission
						&& ctx.kinds.get(p.as_str()) == Some(&ParticipantKind::ExternalAgent)
					{
						errors.push(Violation::new(
							Rule::WorkQueues,
							"external_agent_evidence_incompatible",
							p_path,
							format!(
								"External Agent {p:?} cannot satisfy independent_reading requirements over ACP (ADR 0211, ADR 0252)."
							),
						));
					}
				}
				if all_members {
					if ctx.origins.is_empty() {
						errors.push(Violation::new(
							Rule::WorkQueues,
							"unreachable_independent_reader",
							&base,
							format!(
								"No entry route reaches Work Queue {:?} for independent reading.",
								ctx.queue
							),
						));
					} else {
						for (origin, reached) in &ctx.origins {
							for (idx, p) in participants.iter().enumerate() {
								if !reached.contains(p.as_str()) {
									errors.push(Violation::new(
										Rule::WorkQueues,
										"unreachable_independent_reader",
										format!("{base}/participants/{idx}"),
										format!(
											"Independent reader {p:?} is not guaranteed to receive work via entry and Pass paths from {origin} (optional Ask-only and Back Pass routes do not qualify)."
										),
									));
								}
							}
						}
					}
				}
			}
			EvidenceRequirement::Handoff {
				from,
				to,
				operation,
			} => {
				let mut endpoints_ok = true;
				for (id, pointer) in [(from, format!("{base}/from")), (to, format!("{base}/to"))] {
					if ctx.kinds.get(id.as_str()) == Some(&ParticipantKind::Person) {
						errors.push(Violation::new(
							Rule::WorkQueues,
							"evidence_person_participant",
							pointer,
							format!(
								"Person {id:?} cannot participate in a Work Queue evidence handoff."
							),
						));
						endpoints_ok = false;
					} else if !ctx.kinds.contains_key(id.as_str()) {
						endpoints_ok = false;
					}
				}
				if ctx.mode == ValidationMode::Admission
					&& matches!(
						operation,
						HandoffOperation::Ask | HandoffOperation::BackPass
					) && ctx.kinds.get(from.as_str()) == Some(&ParticipantKind::ExternalAgent)
				{
					errors.push(Violation::new(
						Rule::WorkQueues,
						"external_agent_evidence_incompatible",
						&base,
						format!(
							"External Agent {from:?} cannot originate a {operation:?} evidence handoff over ACP (ADR 0252)."
						),
					));
				}
				if endpoints_ok && !handoff_route_declared(ctx, from, to, operation) {
					errors.push(Violation::new(
						Rule::WorkQueues,
						"undeclared_evidence_handoff",
						&base,
						format!(
							"Handoff ({from:?} -> {to:?}, operation {operation:?}) does not match a declared route for Work Queue {:?}.",
							ctx.queue
						),
					));
				}
			}
		}
	}
}

fn check_member_participant(
	id: &str,
	pointer: &str,
	ctx: &QueueContext<'_>,
	errors: &mut Vec<Violation>,
) -> bool {
	let Some(&kind) = ctx.kinds.get(id) else {
		return false;
	};
	if kind == ParticipantKind::Person {
		errors.push(Violation::new(
			Rule::WorkQueues,
			"evidence_person_participant",
			pointer,
			format!("Person {id:?} cannot satisfy a Work Queue evidence requirement."),
		));
		return false;
	}
	if !ctx.members.contains(id) {
		errors.push(Violation::new(
			Rule::WorkQueues,
			"evidence_non_member_participant",
			pointer,
			format!(
				"Participant {id:?} is not a member of Work Queue {:?}.",
				ctx.queue
			),
		));
		return false;
	}
	if !ctx.origins.is_empty() && !ctx.reachable_any.contains(id) {
		errors.push(Violation::new(
			Rule::WorkQueues,
			"unreachable_evidence_participant",
			pointer,
			format!(
				"Participant {id:?} is not reachable inside Work Queue {:?}.",
				ctx.queue
			),
		));
		return false;
	}
	true
}

fn handoff_route_declared(
	ctx: &QueueContext<'_>,
	from: &str,
	to: &str,
	operation: &HandoffOperation,
) -> bool {
	let from_in = ctx.members.contains(from);
	let to_in = ctx.members.contains(to);
	use HandoffOperation::*;
	match operation {
		Ask => {
			from_in
				&& ctx.doc.threads.iter().any(|t| {
					t.writers.iter().any(|w| w == from)
						&& t.ask.iter().any(|[a, b]| a == from && b == to)
				})
		}
		Pass => {
			(from_in || to_in)
				&& ctx.doc.threads.iter().any(|t| {
					t.writers.iter().any(|w| w == from)
						&& t.pass.iter().any(|[a, b]| a == from && b == to)
						&& !t.back.iter().any(|b| b.pair[0] == from && b.pair[1] == to)
				})
		}
		BackPass => {
			(from_in || to_in)
				&& ctx.doc.threads.iter().any(|t| {
					t.writers.iter().any(|w| w == from)
						&& t.pass.iter().any(|[a, b]| a == from && b == to)
						&& t.back.iter().any(|b| b.pair[0] == from && b.pair[1] == to)
				})
		}
		WorkReturn => (from_in || to_in) && can_work_return(ctx, from, to),
	}
}

fn can_work_return(ctx: &QueueContext<'_>, from: &str, to: &str) -> bool {
	let initial_asked: Vec<&str> = ctx
		.doc
		.threads
		.iter()
		.filter(|t| t.writers.iter().any(|w| w == to))
		.flat_map(|t| t.ask.iter())
		.filter_map(|[asker, asked]| (asker == to).then_some(asked.as_str()))
		.collect();
	initial_asked
		.into_iter()
		.any(|asked| can_forward(ctx.doc, &ctx.members, ctx.all_queue_members, asked, from))
}

/// Check the actual Ask target as well as the final holder against the pinned route.
pub fn reply_route(
	doc: &Topology,
	entries: &BTreeSet<String>,
	asker: &str,
	asked: &str,
	holder: &str,
) -> bool {
	let Some(queue) = doc
		.load_balancing
		.iter()
		.find(|q| q.members.iter().any(|m| entries.contains(m)))
	else {
		return false;
	};
	let members = queue
		.members
		.iter()
		.map(String::as_str)
		.collect::<BTreeSet<_>>();
	let all = doc
		.load_balancing
		.iter()
		.flat_map(|q| q.members.iter().map(String::as_str))
		.collect();
	(members.contains(asker) || members.contains(holder))
		&& doc
			.threads
			.iter()
			.any(|t| team::Work::declared_ask(doc, asker, &t.id, asked))
		&& can_forward(doc, &members, &all, asked, holder)
}
fn can_forward(
	doc: &Topology,
	members: &BTreeSet<&str>,
	all_queue_members: &BTreeSet<&str>,
	asked: &str,
	from: &str,
) -> bool {
	if asked == from {
		return true;
	}
	// Forwarding a held Ask via Pass stays on the same side of the queue boundary.
	let asked_in = members.contains(asked);
	if asked_in != members.contains(from) {
		return false;
	}
	let mut seen = BTreeSet::from([asked]);
	let mut todo = VecDeque::from([asked]);
	while let Some(cur) = todo.pop_front() {
		for thread in &doc.threads {
			if !thread.writers.iter().any(|w| w == cur) {
				continue;
			}
			for [a, b] in &thread.pass {
				if a == cur {
					let target = b.as_str();
					let same_scope = if asked_in {
						members.contains(target)
					} else {
						!all_queue_members.contains(target)
					};
					if same_scope {
						if target == from {
							return true;
						}
						if seen.insert(target) {
							todo.push_back(target);
						}
					}
				}
			}
		}
	}

	false
}
