//! Builtins that change the Run's own conversation, participation or wait.
//! Their receipt and the underlying change commit together.
use super::*;
use aidash_application::work_claims::ClaimProgress;
use aidash_domain::{
	external_operations::ClaimHold,
	ids::{DutyId, MessageId},
	task::{
		AgentRef,
		help::Admission,
		specialist::{NewSpecialist, WorkingSet},
	},
	work_claims::{Acquisition, ClaimedResource},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
	goal_revision: GoalRevision,
	answer_text: String,
	#[serde(default)]
	artifact_versions: Vec<ArtifactVersionRef>,
	#[serde(alias = "expected_active_candidate_id")]
	replaces_candidate_id: Option<CandidateId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Post {
	body: String,
	board_kind: Option<BoardEntryKind>,
	reply_to_id: Option<MessageId>,
	#[serde(default)]
	artifact_refs: Vec<ArtifactVersionRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
	question: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Help {
	agent: AgentRef,
	need: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Specialist {
	agent: AgentRef,
	name: String,
	instructions: String,
	uses: WorkingSet,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Claim {
	resource_kind: String,
	resource_key: String,
	input_version: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Renewal {
	hold: ClaimHold,
	published: ArtifactVersionRef,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Event {
	duty_id: DutyId,
	external_event_key: String,
}

fn decode<T: serde::de::DeserializeOwned>(args: &Value) -> Result<T> {
	serde_json::from_value(args.clone()).map_err(|e| {
		Error::ToolRefused(Box::new(
			ArgumentRefusal::NotDecoded {
				words: e.to_string(),
			}
			.into(),
		))
	})
}

impl Progress {
	pub(super) fn builtin(
		&mut self,
		state: &mut WorkspaceState,
		auth: RunAuthority,
		call: &ToolCall,
		builtin: Option<BuiltinTool>,
		free_slots: u64,
		now: DateTime<Utc>,
	) -> Result<Option<Action>> {
		let Some(tool) = builtin else { return Ok(None) };
		let args = &call.arguments;
		let result = match tool {
			BuiltinTool::Retire => {
				self.record(AgentResult::Done {
					data: json!({"retired":true}),
				})?;
				self.advanced(state, auth, now)?;
				state.leave(auth, Leave::Retire, now)?;
				return Ok(Some(Action::Released));
			}
			BuiltinTool::HumanRequest => {
				let q: Question = decode(args)?;
				let question =
					state.post_run(auth, message(BoardEntryKind::Question, q.question), now)?;
				let key = question.id.to_string();
				self.question = Some(data(
					Source::HumanRequest,
					json!({"question_id":key}),
					json!(question.body),
				));
				self.record(AgentResult::Waiting {
					data: json!({"question_id":key}),
				})?;
				self.advanced(state, auth, now)?;
				state.leave(auth, Leave::ForHuman, now)?;
				state
					.task_mut(auth.task_id)?
					.wait_keys
					.insert(auth.run_id, key);
				return Ok(Some(Action::Released));
			}
			BuiltinTool::CandidateSubmit => {
				let value: Candidate = decode(args)?;
				// Starting a judgment can pause the Task and release our
				// lease. Account for this step while we still hold it.
				self.advanced(state, auth, now)?;
				let submitted = state.submit(
					auth,
					Submission {
						id: Uuid::new_v4().into(),
						goal_revision: value.goal_revision,
						answer_text: value.answer_text,
						artifact_versions: value.artifact_versions,
						replaces: value.replaces_candidate_id,
					},
					now,
				)?;
				use aidash_domain::candidate::Submitted;
				let data = match submitted {
					Submitted::Pending(id) => {
						json!({"candidate_id":id,"status":"pending_judgment"})
					}
					Submitted::Queued(id) => json!({"candidate_id":id,"status":"queued"}),
					Submitted::Same(id) => json!({"candidate_id":id,"status":"existing"}),
				};
				self.record(AgentResult::Done { data })?;
				self.save(state, auth)?;
				return Ok(Some(
					if state.task(auth.task_id)?.task.status == aidash_domain::TaskStatus::Active {
						Action::Progress
					} else {
						Action::Released
					},
				));
			}
			BuiltinTool::MessagePost => {
				let post: Post = decode(args)?;
				let posted = state.post_run(
					auth,
					NewMessage {
						id: Uuid::new_v4().into(),
						reply_to: post.reply_to_id,
						board_kind: post.board_kind,
						body: post.body,
						artifact_refs: post.artifact_refs,
					},
					now,
				)?;
				serde_json::to_value(posted)?
			}
			BuiltinTool::TaskWait => {
				let event: Event = decode(args)?;
				self.record(AgentResult::Waiting { data: args.clone() })?;
				self.advanced(state, auth, now)?;
				state.wait_for_event(auth, event.duty_id, &event.external_event_key, now)?;
				return Ok(Some(Action::Released));
			}
			BuiltinTool::AgentDiscover => {
				let task = state.task(auth.task_id)?;
				json!({"agents":task.agents,"specialists":task.specialists.keys().collect::<Vec<_>>()})
			}
			BuiltinTool::SpecialistCreate => {
				let Specialist {
					agent,
					name,
					instructions,
					uses,
				} = decode(args)?;
				serde_json::to_value(state.create_specialist(
					auth,
					NewSpecialist {
						agent,
						name,
						instructions,
						uses,
					},
					now,
				)?)?
			}
			BuiltinTool::HelpRequest => {
				let request: Help = decode(args)?;
				match state.request_help(auth, request.agent, &request.need, free_slots, now)? {
					Admission::Joined(run) => json!({"status":"joined","run_id":run.id}),
					Admission::Already(id) => json!({"status":"already_joined","run_id":id}),
					Admission::WaitsForSlot => json!({"status":"waiting_for_slot"}),
					Admission::Dropped => json!({"status":"dropped"}),
				}
			}
			BuiltinTool::WorkClaim => {
				let claim: Claim = decode(args)?;
				let resource = ClaimedResource {
					task_id: auth.task_id,
					resource_kind: claim.resource_kind,
					resource_key: claim.resource_key,
					input_version: claim.input_version,
				};
				let (id, acquired) = state.claim_work(auth, resource, now)?;
				match acquired {
					Acquisition::Granted(generation) | Acquisition::Held(generation) => {
						json!({"claim_id":id,"claim_generation":generation})
					}
					Acquisition::Waiting => json!({"claim_id":id,"status":"waiting"}),
				}
			}
			BuiltinTool::WorkClaimRelease => {
				state.release_claim(auth, decode(args)?, now)?;
				json!({"released":true})
			}
			// Test results and measured counters require a host observation.
			// Only immutable publications can be cited directly by an Agent.
			BuiltinTool::WorkClaimRenew if args.get("published").is_some() => {
				let renewal: Renewal = decode(args)?;
				serde_json::to_value(state.renew_claim(
					auth,
					renewal.hold,
					ClaimProgress::Published(renewal.published),
					now,
				)?)?
			}
			BuiltinTool::MemoryLookup => {
				let query: Lookup = decode(args)?;
				query.validate()?;
				self.lookups.push((self.history.len(), query));
				json!({"message":"Memory is not replayed. Call memory_lookup again for current suggestions."})
			}
			_ => return Ok(None),
		};
		self.record(AgentResult::Done { data: result })?;
		self.advanced(state, auth, now)?;
		Ok(Some(Action::Progress))
	}

	/// The rejected transaction has rolled back. No tool was dispatched.
	pub fn reject(
		state: &mut WorkspaceState,
		auth: RunAuthority,
		error: Error,
		now: DateTime<Utc>,
	) -> Result<Action> {
		let mut stale = None;
		let outcome = match error {
			Error::ToolRefused(reason) => AgentResult::rejected(reason.as_ref()),
			Error::StaleCandidate {
				current,
				goal_revision,
			} => {
				use aidash_domain::candidate::CandidateRefusal;
				stale = Some((current, goal_revision));
				AgentResult::rejected(&match current {
					Some(current) => CandidateRefusal::Stale { current },
					None => CandidateRefusal::NothingToReplace,
				})
			}
			Error::Domain(aidash_domain::Error::Invalid(words)) | Error::Invalid(words) => {
				AgentResult::rejected(&ArgumentRefusal::NotDecoded { words })
			}
			Error::ForbiddenBecause(reason) => AgentResult::rejected(&reason),
			Error::NotFound(_) => AgentResult::rejected(&aidash_domain::forbidden::not_found()),
			Error::Conflict(_) => AgentResult::rejected(&ArgumentRefusal::NotDecoded {
				words: "The requested version or state has changed. Read it again.".into(),
			}),
			other => return Err(other),
		};
		state.admit(auth, now)?;
		let mut progress = Self::load(state, auth)?;
		if progress.invocation.is_some() {
			return Err(Error::Conflict("already started tool".into()));
		}
		if progress.answer.take().is_some() {
			progress.notice(Source::Step, json!({"answer_refused":outcome}));
		} else {
			progress.record(outcome)?;
			if let Some((current, revision)) = stale
				&& let Some(NativeMessage::Tool { envelope, .. }) = progress.history.last_mut()
			{
				envelope.content["current_candidate_id"] = json!(current);
				envelope.content["goal_revision"] = json!(revision);
			}
		}
		progress.advanced(state, auth, now)?;
		Ok(Action::Progress)
	}
}
