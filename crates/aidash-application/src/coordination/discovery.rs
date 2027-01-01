//! Pending work survives retirement of the originating Participants.
use super::*;
use aidash_domain::{ids::NoteId, task::GoalText};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Discovery {
	/// Independent reviews use the execution and billing of a Dreaming Run only.
	#[serde(default)]
	pub maintenance: BTreeSet<RunId>,
	/// The reviewed seats are distinct from the set of Agents available for help.
	#[serde(default)]
	pub starting: Vec<AgentRef>,
	#[serde(default)]
	pub hints: BTreeMap<NoteId, (i64, aidash_domain::memory::extraction::SearchHints)>,
	#[serde(default)]
	pub improvements: BTreeMap<Uuid, super::improvements::PrivateRevision>,
	#[serde(default)]
	pub outgoing: BTreeMap<aidash_domain::ids::DutyEventId, Cause>,
	#[serde(default)]
	pub lineage: BTreeMap<NoteId, BTreeMap<NoteId, i64>>,
	#[serde(default)]
	pub claim_cases: BTreeMap<aidash_domain::ids::ClaimId, String>,
	pub cases: BTreeSet<String>,
	pub proposals: BTreeMap<Uuid, TaskProposal>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskProposal {
	pub title: String,
	pub request: GoalText,
	pub reason: String,
	pub created_at: DateTime<Utc>,
	pub evidence: BTreeMap<NoteId, i64>,
	pub decision: Option<Value>,
}

impl WorkspaceState {
	pub fn propose_task(
		&mut self,
		auth: RunAuthority,
		title: String,
		request: GoalText,
		reason: String,
		now: DateTime<Utc>,
	) -> Result<Uuid> {
		self.participant(auth, now)?;
		self.suggest_work(
			auth.task_id,
			TaskProposal {
				title,
				request,
				reason,
				created_at: now,
				evidence: BTreeMap::new(),
				decision: None,
			},
		)
	}

	pub(crate) fn suggest_work(&mut self, origin: TaskId, proposal: TaskProposal) -> Result<Uuid> {
		if proposal.title.trim().is_empty()
			|| proposal.title.chars().count() > 200
			|| proposal.title.chars().any(char::is_control)
			|| proposal.reason.trim().is_empty()
			|| proposal.reason.len() > 4096
		{
			return Err(Error::Invalid(
				"A proposed Task needs a title and a brief reason".into(),
			));
		}
		let proposals = &mut self.task_mut(origin)?.discovery.proposals;
		if let Some((id, _)) = proposals
			.iter()
			.find(|(_, p)| p.request == proposal.request && p.evidence == proposal.evidence)
		{
			return Ok(*id);
		}
		let id = Uuid::new_v4();
		proposals.insert(id, proposal);
		Ok(id)
	}

	pub fn pending_task(
		&self,
		person: IdentityId,
		origin: TaskId,
		id: Uuid,
	) -> Result<&TaskProposal> {
		self.access(person)?;
		let task = self.task(origin)?;
		let missing = || Error::NotFound("Task proposal".into());
		if task.task.requester_identity_id != person {
			return Err(missing());
		}
		let proposal = task
			.discovery
			.proposals
			.get(&id)
			.filter(|p| p.decision.is_none())
			.ok_or_else(missing)?;
		if !proposal.evidence.is_empty() {
			let live = self.live_sources();
			for (id, revision) in &proposal.evidence {
				if !self.memory.get(id).is_some_and(|n| {
					n.workspace_id == self.workspace.id
						&& n.revision == *revision
						&& n.is_readable(&live)
				}) {
					return Err(missing());
				}
			}
		}
		Ok(proposal)
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cause {
	pub root: TaskId,
	pub depth: u8,
	pub case_key: String,
}

impl WorkspaceState {
	pub fn cause(&self, task: &TaskState) -> Option<&Cause> {
		let id = task.task.duty_event_id?;
		self.tasks
			.values()
			.find_map(|s| s.discovery.outgoing.get(&id))
	}

	pub fn observe(
		&mut self,
		auth: RunAuthority,
		topic: &str,
		case_key: &str,
		observation: &str,
		now: DateTime<Utc>,
	) -> Result<Value> {
		use aidash_domain::duties::{EventInput, EventOutcome, Intake};
		self.participant(auth, now)?;
		if !topic.starts_with("observation.")
			|| topic.len() > 256
			|| case_key.trim().is_empty()
			|| case_key.len() > 256
			|| observation.trim().is_empty()
			|| observation.len() > 4096
		{
			return Err(Error::Invalid(
				"Supply an observation.* topic, case key and brief observation".into(),
			));
		}
		let task = self.task(auth.task_id)?;
		let (root, depth) = self
			.cause(task)
			.map_or((auth.task_id, 1), |c| (c.root, c.depth + 1));
		let normalized = observation.split_whitespace().collect::<Vec<_>>().join(" ");
		let key = aidash_domain::registry::digest(&serde_json::json!([
			root, case_key, topic, normalized
		]));
		let payload = serde_json::json!({"case_key":case_key,"observation":observation});
		let intake = self.workspace_event(
			topic,
			EventInput {
				external_event_key: key,
				payload,
			},
			Some(case_key.to_owned()),
			now,
		)?;
		let mut count = 0;
		let limit = self.discovery_policy.max_hops.clamp(1, 32);
		for admitted in intake {
			if let Intake::Recorded(id) = admitted {
				self.task_mut(auth.task_id)?.discovery.outgoing.insert(
					id,
					Cause {
						root,
						depth,
						case_key: case_key.into(),
					},
				);
				if depth > limit {
					let event = self
						.duties
						.events
						.iter_mut()
						.find(|e| e.id == id)
						.expect("recorded event");
					event.end(
						EventOutcome::Failed,
						"Observation chain reached its limit".into(),
						now,
					)?;
				} else {
					count += 1
				}
			}
		}
		Ok(serde_json::json!({"recorded":count,"limit_reached":depth>limit}))
	}

	pub fn related_work(&self, auth: RunAuthority, key: &str, now: DateTime<Utc>) -> Result<Value> {
		self.participant(auth, now)?;
		let mut related = Vec::new();
		for s in self
			.tasks
			.values()
			.filter(|s| {
				s.task.id != auth.task_id
					&& s.task.workspace_id == auth.workspace_id
					&& s.discovery.cases.contains(key)
			})
			.take(20)
		{
			let goal = s
				.goals
				.last()
				.map(|g| g.text.as_str().chars().take(160).collect::<String>());
			let belongs = |id, resource: &str| {
				s.discovery.claim_cases.get(&id).map_or_else(
					|| resource == key || s.discovery.cases.len() == 1,
					|k| k == key,
				)
			};
			let claims = s
				.claims
				.iter()
				.filter(|claim| {
					claim.is_live(now) && belongs(claim.id, &claim.resource.resource_key)
				})
				.count();
			let actions: Vec<_> = s
				.operations
				.iter()
				.filter(|op| match op.claim {
					Some(hold) => belongs(hold.claim_id, &op.key.target_key),
					None => op.key.target_key == key || s.discovery.cases.len() == 1,
				})
				.take(10)
				.map(|op| serde_json::json!({"operation":op.key.operation_name,"state":op.state}))
				.collect();
			related.push(serde_json::json!({
				"task_id":s.task.id,"goal":goal,"status":s.task.status,
				"active_claims":claims,"actions":actions
			}));
		}
		Ok(serde_json::json!({"related":related}))
	}
}

/// Workspace overrides are independent of the Notes that supplied a translation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
	pub max_hops: u8,
	pub equivalents: BTreeSet<(String, String)>,
	pub rejected: BTreeSet<(String, String)>,
}
impl Default for Policy {
	fn default() -> Self {
		Self {
			max_hops: 8,
			equivalents: BTreeSet::new(),
			rejected: BTreeSet::new(),
		}
	}
}
impl Policy {
	pub fn validate(&self) -> Result<()> {
		if !(1..=32).contains(&self.max_hops)
			|| self.equivalents.len() + self.rejected.len() > 1024
			|| self.equivalents.iter().chain(&self.rejected).any(|(a, b)| {
				[a, b]
					.iter()
					.any(|t| t.trim().is_empty() || t.len() > 100 || t.contains('\0'))
			}) {
			return Err(Error::Invalid(
				"Use 1 to 32 hops and nonempty search terms".into(),
			));
		}
		Ok(())
	}
}
