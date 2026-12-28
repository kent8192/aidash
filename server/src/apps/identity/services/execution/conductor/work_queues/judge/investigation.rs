//! An Item assessment stays on its original generation across all evidence lookups.
use super::*;
use crate::apps::execution::{models::RunInput, repositories::goal_evidence};
use crate::store::Store;
use aidash_application::ports::execution::investigation as tools;
use aidash_domain::goal::investigation::{Extension, Investigation, Observation, Outcome};

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Checkpoint {
	pub state: Investigation,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub closed: bool,
	pub until: Option<chrono::DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub refresh_until: Option<chrono::DateTime<Utc>>,
}

impl Checkpoint {
	pub(super) fn resolve(&mut self, id: Uuid, status: Outcome) -> Result<()> {
		// The exact provider duration is unavailable after an uncertain send.
		// Charge at most the original response deadline, never the operator wait.
		let bound = self.state.remaining().1.min(120_000);
		self.state.settle(id, status, bound, None, vec![])?;
		self.until = None;
		Ok(())
	}
	pub fn as_retry(&self) -> ParseRetry {
		ParseRetry::Investigation(Box::new(self.clone()))
	}

	/// Persist the deadline, never the rejected request or its credentials.
	/// Rebuild the model input under current authority for every physical send.
	pub(super) fn retry(&self) -> aidash_application::model_calls::PlanRetry {
		self.refresh_until.map_or_else(Default::default, |until| {
			let left = (until - Utc::now()).to_std().unwrap_or_default();
			aidash_application::model_calls::PlanRetry::after_refresh(
				std::time::Instant::now() + left,
			)
		})
	}

	pub(super) fn note_refresh(
		&mut self,
		plan: &mut aidash_application::model_calls::PlanRetry,
	) -> bool {
		self.refresh_until = None;
		if plan.take().is_none() {
			return false;
		}
		self.refresh_until = plan
			.deadline()
			.and_then(|deadline| {
				chrono::Duration::from_std(
					deadline.saturating_duration_since(std::time::Instant::now()),
				)
				.ok()
			})
			.and_then(|left| Utc::now().checked_add_signed(left));
		self.refresh_until.is_some()
	}

	pub fn parse_index(&self) -> u8 {
		u8::from(
			self.state
				.attempts
				.iter()
				.rev()
				.take_while(|a| a.turn == self.state.turn)
				.any(|a| a.outcome == Outcome::Malformed),
		)
	}

	pub fn identity(&self) -> (String, Uuid, Vec<Uuid>) {
		let key = format!("judgment:{}:turn:{}", self.state.id, self.state.turn);
		let prior = self
			.state
			.attempts
			.iter()
			.filter(|a| a.turn == self.state.turn)
			.map(|a| a.id)
			.collect::<Vec<_>>();
		let id = Uuid::new_v5(
			&self.state.id,
			format!("{}:{}", self.state.turn, prior.len()).as_bytes(),
		);
		(key, id, prior)
	}
}

impl JudgeCandidate {
	pub(super) fn final_submitters(&self) -> BTreeSet<String> {
		self.exec
			.final_submissions
			.iter()
			.filter_map(|(name, submission)| {
				let current = self.exec.participants.get(name)?.source()?;
				(current == *submission
					&& self.exec.output_sources.get(name) == Some(submission)
					&& self.exec.participant_outputs.contains_key(name))
				.then(|| name.clone())
			})
			.collect()
	}

	pub(super) async fn fallback(
		&self,
		access: &mut Access,
		creator: &Run,
	) -> Result<Option<aidash_domain::registry::EntityRef>> {
		let exits = self.final_submitters();
		let sole;
		let run = if self.exec.investigate && exits.len() == 1 {
			let name = exits.first().unwrap();
			if let Some(model) = self
				.exec
				.pinned()
				.and_then(|pin| pin.bindings.get(name))
				.and_then(|binding| binding.model.as_ref())
			{
				return Ok(Some(model.model.clone()));
			}
			let source = &self.exec.output_sources[name];
			sole = RunInput::read_run(&mut **access.tx, source.run).await?;
			&sole
		} else {
			creator
		};
		if let Some(model) = run
			.context
			.binding_snapshot
			.as_deref()
			.and_then(|s| s.task_model.as_ref())
		{
			return Ok(Some(model.model.clone()));
		}
		run.context
			.binding_snapshot
			.as_deref()
			.map(|snapshot| AgentConfig::from_snapshot(snapshot))
			.transpose()
			.map(|agent| agent.and_then(|a| a.required_model().ok().cloned()))
			.map_err(Into::into)
	}

	pub(super) async fn write_checkpoint(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		before: Option<&Checkpoint>,
		after: &Checkpoint,
	) -> Result<()> {
		if let Some(before) = before {
			if !self
				.replace_retry(tx, before.as_retry(), after.as_retry())
				.await?
			{
				return Err(Error::Conflict(
					"Judgment advanced on another worker".into(),
				));
			}
		} else {
			SubnodeOperationReceipt::save(
				tx,
				&self.tenant,
				self.creator_run_id,
				&self.parse_key(),
				&self.receipt_identity(),
				serde_json::to_value(after.as_retry())?,
			)
			.await?;
		}
		Ok(())
	}

	pub(super) async fn checkpoint(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	) -> Result<Option<Checkpoint>> {
		match self.retry_state(tx).await? {
			Some(ParseRetry::Investigation(progress)) => Ok(Some(*progress)),
			_ => Ok(None),
		}
	}

	pub(super) async fn recheck_results(
		&self,
		access: &mut Access,
		store: &Store,
		state: &Investigation,
		model: Option<&aidash_domain::registry::EntityRef>,
	) -> Result<()> {
		let model = model.or_else(|| state.attempts.last().map(|a| &a.model));
		if let Some(model) = model {
			crate::authorization::catalog::entry(access, model, "model.infer").await?;
			for source in self.exec.participants.values().filter_map(|p| p.source()) {
				let run = RunInput::read_run(&mut **access.tx, source.run).await?;
				if run.task_id != source.task {
					return Err(Error::Conflict(evidence::STALE_MANIFEST.into()));
				}
				let mut retire = BTreeSet::new();
				let mut reader = super::super::borrow_run(access, &mut retire, store, &run)
					.await?
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::ReadRecheckFailed,
					))?;
				let checked =
					crate::authorization::catalog::entry(&mut reader, model, "model.infer").await;
				reader.finish_borrow().await?;
				checked?;
			}
		}
		for observation in &state.observations {
			if let Some(run) = observation.source_run {
				if !self
					.exec
					.participants
					.values()
					.filter_map(|p| p.source())
					.any(|s| s.run == run)
				{
					return Err(Error::Conflict(evidence::STALE_MANIFEST.into()));
				}
				let source = RunInput::read_run(&mut **access.tx, run).await?;
				goal_evidence::recheck_observation(access, store, &source, observation).await?;
			}
		}
		Ok(())
	}
}

pub(super) async fn verify(access: &mut Access, store: &Store, run: &Run) -> Result<()> {
	let refused = || Error::ForbiddenBecause(aidash_domain::ForbiddenReason::ReadRecheckFailed);
	goal_evidence::recheck_conversation(access, run).await?;
	let mut retire = BTreeSet::new();
	let mut reader = super::super::borrow_run(access, &mut retire, store, run)
		.await?
		.ok_or_else(refused)?;
	let checked = goal_evidence::recheck_conversation(&mut reader, run).await;
	reader.finish_borrow().await?;
	checked
}

async fn lookup(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &TenancyScope,
	c: &JudgeCandidate,
	progress: &Checkpoint,
) -> Result<Observation> {
	let (ordinal, call) = progress.state.next().ok_or(Error::ContextOverflow)?;
	let turn = progress.state.turn;
	let refused = || tools::refused(turn, ordinal);
	let Some(query) = tools::Query::parse(call) else {
		return Ok(refused());
	};
	let Some(source) = c
		.exec
		.participants
		.values()
		.filter_map(|p| p.source())
		.find(|s| s.run == query.run())
	else {
		return Ok(refused());
	};
	let creator = f.store.run(outside, scope, c.creator_run_id).await?;
	let run = f.store.run(outside, scope, source.run).await?;
	if run.task_id != source.task {
		return Ok(refused());
	}
	let metadata = creator.metadata();
	let observation = crate::authorization::execution::with_run_access(
		outside,
		&f.store,
		&metadata,
		true,
		async |access| {
			let current = super::super::super::saved(access, c.root)
				.await?
				.ok_or(Error::ContextOverflow)?;
			if !matches_snapshot(&current, c) {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			c.recheck_results(access, &f.store, &progress.state, None)
				.await?;
			verify(access, &f.store, &run).await?;
			if let tools::Query::Journal(j) = &query {
				let Some(entries) = goal_evidence::judge_journal(access, &f.store, &run, j).await?
				else {
					return Ok(Some(refused()));
				};
				return Ok(Some(tools::journal(turn, ordinal, &run, j, &entries)));
			}
			Ok(None)
		},
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotGranted,
	))?;
	if let Some(o) = observation {
		return Ok(o);
	}
	if let tools::Query::Check(check) = &query {
		let op = Uuid::new_v5(
			&progress.state.id,
			format!("tests:{}:{turn}:{ordinal}", run.id).as_bytes(),
		);
		if let Some((mut result, elapsed)) =
			crate::apps::execution::repositories::task_pods::judgment::check(
				outside,
				&f.store,
				&creator,
				&run,
				check.suite,
				op,
				progress.state.remaining().1,
			)
			.await?
		{
			result["active_ms"] = json!(elapsed);
			return Ok(Observation {
				turn,
				ordinal,
				operation: "rerun_tests".into(),
				source_run: Some(run.id),
				target: None,
				result,
			});
		}
	}
	if let tools::Query::File(file) = query
		&& let Some((id, result)) =
			goal_evidence::judge_file(outside, &f.store, &creator, &run, &file).await?
	{
		return Ok(Observation {
			turn,
			ordinal,
			operation: "file_read".into(),
			source_run: Some(run.id),
			target: Some(id),
			result,
		});
	}
	Ok(refused())
}

pub(super) async fn resume(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	scope: &TenancyScope,
	c: &JudgeCandidate,
	snapshot: &evidence::Snapshot,
) -> Result<Option<Checkpoint>> {
	let mut progress = f
		.store
		.control_pool
		.atomic_with(outside, scope, async |tx| {
			if let Some(saved) = c.checkpoint(tx).await? {
				return Ok(saved);
			}
			let settings = goal_judge::settings(tx, &c.tenant).await?;
			let id = Uuid::new_v5(&c.item_task_id, c.receipt_identity().as_bytes());
			let creator = RunInput::read_run(tx, c.creator_run_id).await?;
			let allowance = settings.limits(c.item_task_id, Some((creator.task_id, &c.queue_name)));
			Ok(Checkpoint {
				state: Investigation::new(id, snapshot.fingerprint.clone(), allowance),
				closed: false,
				until: None,
				refresh_until: None,
			})
		})
		.await?;
	if progress.closed
		|| progress.state.uncertain()
		|| progress.state.fingerprint != snapshot.fingerprint
		|| progress.state.incomplete
	{
		return Ok(None);
	}
	// An extension can unblock an interrupted batch. Drain that batch
	// before reserving a new dispatch, even after a second time limit.
	loop {
		while progress.state.next().is_some() {
			let o = lookup(outside, f, scope, c, &progress).await?;
			let before = progress.clone();
			let elapsed = if o.operation == "rerun_tests" {
				o.result["active_ms"].as_u64().unwrap_or_default()
			} else {
				0
			};
			progress.state.observe(o, elapsed)?;
			f.store
				.control_pool
				.atomic_with(outside, scope, async |tx| {
					c.write_checkpoint(tx, Some(&before), &progress).await
				})
				.await?;
		}
		if !progress.state.exhausted() {
			return Ok(Some(progress));
		}
		let creator = f.store.run(outside, scope, c.creator_run_id).await?;
		let metadata = creator.metadata();
		let held = crate::authorization::execution::with_run_access(
			outside,
			&f.store,
			&metadata,
			true,
			async |access| {
				let Some(mut saved) = lock_and_load_state(access, c.root, false).await? else {
					return Ok(true);
				};
				if !matches_snapshot(&saved, c) {
					return Ok(true);
				}
				let before = progress.clone();
				let ceiling = goal_judge::settings(&mut **access.tx, &c.tenant)
					.await?
					.ceilings;
				if let Some(ext) = &progress.state.pending {
					let Some(answer) = crate::apps::execution::models::HumanRequest::read_in(
						&mut **access.tx,
						ext.request,
						false,
					)
					.await?
					.filter(|r| r.response.is_some()) else {
						return Ok(true);
					};
					progress.state.answer(
						ext.request,
						tools::extension_approved(&answer, creator.id),
						ceiling,
					);
				} else if let Some(increment) = progress.state.extension(ceiling) {
					let thread = access.thread(creator.thread_id).await?;
					let resource = access.resource("run", creator.id, thread.attributes);
					access.require(&resource, "human.request").await?;
					let request = f
						.store
						.human_request_in(
							&mut **access.tx,
							&creator,
							"APPROVAL_REQUIRED",
							&progress.state.prompt(increment),
							&format!(
								"judgment:{}:extend:{}",
								progress.state.id,
								progress.state.answered.len()
							),
						)
						.await?;
					progress.state.pending = Some(Extension {
						request: request.id,
						increment,
					});
				} else {
					progress.state.incomplete = true
				}
				let held = progress.state.pending.is_some() || progress.state.incomplete;
				if held && c.exec.phase != ItemPhase::JudgmentHold {
					saved
						.change_in(
							&f.store,
							&mut **access.tx,
							super::super::JournalChange::JudgmentHold {
								queue: c.queue_name.clone(),
								item: c.item_id.clone(),
								task: c.item_task_id,
								held: true,
								cause: Some(HoldCause::InvestigationAllowanceExhausted),
							},
							format!("judgment:{}:held", progress.state.id),
						)
						.await?;
					sync_queue(&mut saved, &c.queue_name)?;
				}
				if held {
					let reason = if progress.state.incomplete {
						"Verification incomplete. Investigation allowance exhausted or extension refused."
					} else {
						"Judgment Hold awaiting human approval for additional investigation."
					};
					if let Some(queue) = saved.runtime.queues.get_mut(&c.queue_name) {
						queue.update_progress(&c.item_id, |p| {
							super::super::push_progress_event(
								p,
								"judgment_hold",
								None,
								None,
								None,
								None,
								None,
								Some(reason.into()),
							);
							if let Some(event) = p.history.last_mut() {
								event.judgment_run = Some(progress.state.activity());
							}
							p.evidence_history.push(
								json!({"judgment_run":progress.state.report(),"outcome":"held"}),
							);
						});
					}
					persist_state_in_tx(&mut **access.tx, c.root, &mut saved).await?;
				}
				c.write_checkpoint(&mut **access.tx, Some(&before), &progress)
					.await?;
				Ok(held)
			},
		)
		.await?
		.unwrap_or(true);
		if held {
			return Ok(None);
		}
	}
}

#[cfg(test)]
#[test]
fn a_refreshed_credential_cannot_reset_a_parse_retry_or_request_another_refresh() {
	let mut progress = Checkpoint {
		state: Investigation::new(Uuid::new_v4(), "pin".into(), Default::default()),
		closed: false,
		until: None,
		refresh_until: None,
	};
	for outcome in [Outcome::Malformed, Outcome::Failed] {
		let id = Uuid::new_v4();
		progress
			.state
			.reserve(
				id,
				aidash_domain::registry::EntityRef {
					id: "model".into(),
					version: "1".into(),
				},
			)
			.unwrap();
		progress
			.state
			.settle(id, outcome, 20, None, vec![])
			.unwrap();
	}
	let mut retry = aidash_application::model_calls::PlanRetry::default();
	let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
	let _ = retry.refreshed(Default::default(), deadline);
	assert!(progress.note_refresh(&mut retry));
	let mut recovered: Checkpoint = serde_json::from_value(json!(progress)).unwrap();
	assert_eq!(recovered.parse_index(), 1);
	assert_eq!(recovered.state.remaining(), (38, 899960));
	let mut retry = recovered.retry();
	assert!(retry.deadline().is_some());
	let _ = retry.refreshed(Default::default(), deadline);
	assert!(!recovered.note_refresh(&mut retry));
	assert!(recovered.retry().deadline().is_none());
}
