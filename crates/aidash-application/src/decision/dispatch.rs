//! Single-use dispatch and recovery preserve charges, authority and original port errors.
use super::*;
use aidash_domain::ForbiddenReason;

#[derive(Default)]
pub(super) struct BatchResult {
	pub evidence: Option<AttemptEvidence>,
	pub answers: BTreeMap<String, Probability>,
	pub restrictions: Option<Restrictions>,
	pub state_expiry: Option<Option<DateTime<Utc>>>,
	pub failure: Option<(Reason, Error)>,
	/// The failure is this Route's unavailability: a fresh dispatch failed or
	/// answered invalidly, so the next Route may be asked (ADR 0066).
	pub next_route: bool,
}

pub(super) fn stable_id(value: &Value) -> Uuid {
	// A deterministic 128-bit identity from the canonical SHA-256 commitment.
	Uuid::parse_str(&digest(value)[7..39]).expect("canonical digest contains 32 hex digits")
}

pub(super) fn decision_id(input: &Evaluation<'_>, state: &str, window: usize, route: u32) -> Uuid {
	decision_identity(
		input.boundary,
		&input.decider.pin,
		&input.decider.restrictions,
		state,
		&input.disclosure.sources,
		window,
		route,
	)
}

/// The stable identity of one decision: the inputs that must all be the
/// same for a recovery to reuse its charged answers. A journal recomputes it
/// at commit, so evidence can never describe other inputs under it. Each
/// Decider Route and each outage retry is a decision of its own, so a retry
/// never meets the uncertain attempts of the one before it (ADR 0066).
pub fn decision_identity(
	boundary: &Boundary,
	decider: &DeciderPin,
	binding_restrictions: &Restrictions,
	state: &str,
	sources: &[SourcePin],
	window: usize,
	route: u32,
) -> Uuid {
	aidash_domain::decision::charged_decision_identity(
		boundary,
		decider,
		binding_restrictions,
		state,
		sources,
		window,
		route,
	)
}

/// The stable identity of one Decision Attempt of a decision. A journal
/// recomputes it before charging, so an attempt is never charged under another key.
pub fn attempt_identity(decision: Uuid, request_digest: &str, questions: &[String]) -> Uuid {
	aidash_domain::decision::charged_attempt_identity(decision, request_digest, questions)
}

pub(super) fn record(
	input: &Evaluation<'_>,
	decision: Uuid,
	state: &str,
	request: &PreparedRequest,
	route: u32,
) -> Result<DispatchRecord> {
	let questions: Vec<_> = request.questions.keys().cloned().collect();
	let request_digest = request.digest();
	Ok(DispatchRecord {
		attempt: attempt_identity(decision, &request_digest, &questions),
		question_digest: question_digest(&request.questions, &questions)?,
		decision,
		boundary: input.boundary.clone(),
		decider: input.decider.pin.clone(),
		binding_restrictions: input.decider.restrictions.clone(),
		route,
		request_digest,
		state_digest: state.into(),
		questions,
		mode: input.decider.config.mode,
	})
}

fn validate_permit(
	record: &DispatchRecord,
	permit: &DispatchPermit,
	recovered: bool,
) -> Result<()> {
	let mut saved = permit.record.clone();
	if recovered {
		// The journal fences recovery using the new lease; immutable inputs must match.
		saved.boundary.worker = record.boundary.worker;
		saved.boundary.run_revision = record.boundary.run_revision;
	}
	if &saved != record
		|| permit.owner_receipts.is_empty()
		|| permit.owner_receipts.values().any(Uuid::is_nil)
	{
		return Err(Error::Invalid(
			"decision dispatch lacks exact durable owner receipts".into(),
		));
	}
	Ok(())
}

pub(super) fn validate_recovered_identity(
	input: &Evaluation<'_>,
	decision: Uuid,
	state: &str,
	questions: &Questions,
	recovered: &[RecoveredAttempt],
	route: u32,
) -> Result<()> {
	let mut coverage = BTreeSet::new();
	for prior in recovered {
		let saved = &prior.permit.record;
		validate_digest(&saved.request_digest)?;
		if saved.questions.is_empty()
			|| saved
				.questions
				.iter()
				.any(|q| !questions.contains_key(q) || !coverage.insert(q))
		{
			return Err(Error::Invalid(
				"corrupt recovered decision question coverage".into(),
			));
		}
		let expected = DispatchRecord {
			attempt: attempt_identity(decision, &saved.request_digest, &saved.questions),
			question_digest: question_digest(questions, &saved.questions)?,
			decision,
			boundary: input.boundary.clone(),
			decider: input.decider.pin.clone(),
			binding_restrictions: input.decider.restrictions.clone(),
			route,
			request_digest: saved.request_digest.clone(),
			state_digest: state.into(),
			questions: saved.questions.clone(),
			mode: input.decider.config.mode,
		};
		validate_permit(&expected, &prior.permit, true)?;
		let request = PreparedRequest {
			body: vec![],
			questions: saved
				.questions
				.iter()
				.map(|q| (q.clone(), questions[q].clone()))
				.collect(),
		};
		validate_recovered_answers(prior, &request)?;
	}
	Ok(())
}

pub(super) fn validate_recovered_plan(
	records: &[DispatchRecord],
	requests: &[PreparedRequest],
	recovered: &[RecoveredAttempt],
) -> Result<()> {
	let mut ids = BTreeSet::new();
	for prior in recovered {
		let Some(index) = records
			.iter()
			.position(|record| record.attempt == prior.permit.record.attempt)
		else {
			return Err(Error::Conflict(
				"decision recovery differs from its charged request plan".into(),
			));
		};
		if !ids.insert(prior.permit.record.attempt) {
			return Err(Error::Invalid(
				"duplicate recovered decision attempt".into(),
			));
		}
		validate_permit(&records[index], &prior.permit, true)?;
		validate_recovered_answers(prior, &requests[index])?;
	}
	Ok(())
}

fn validate_recovered_answers(prior: &RecoveredAttempt, request: &PreparedRequest) -> Result<()> {
	prior.provider_report.validate()?;
	match (&prior.answers, prior.status) {
		(Some(answers), AttemptStatus::Answered) => {
			Ok(validate_answers(&request.questions, answers)?)
		}
		(None, AttemptStatus::Failed | AttemptStatus::Uncertain | AttemptStatus::NotDispatched) => {
			Ok(())
		}
		_ => Err(Error::Invalid("corrupt recovered decision answers".into())),
	}
}

pub(super) fn error_reason(error: &Error, origin: Reason) -> Reason {
	if matches!(
		error,
		Error::Forbidden | Error::ForbiddenBecause(_) | Error::Unauthorized
	) {
		Reason::Forbidden
	} else {
		origin
	}
}

pub(super) fn intersect_expiry(
	old: Option<DateTime<Utc>>,
	new: Option<DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
	match (old, new) {
		(Some(old), Some(new)) => Some(old.min(new)),
		_ => None,
	}
}

impl BatchResult {
	fn approve(
		&mut self,
		current: Approval,
		input: &Evaluation<'_>,
		config: &DeciderConfig,
		route: &Restrictions,
	) -> Result<()> {
		let restrictions = self
			.restrictions
			.as_ref()
			.unwrap_or(route)
			.intersect(&current.restrictions, config)?;
		// Retain a valid restrictive approval even when it denies this dispatch.
		let forbidden = restrictions.forbid_apply && config.mode == Mode::Enforce;
		self.restrictions = Some(restrictions);
		if forbidden {
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		let expiry = current
			.state_retention
			.expires_at(input.now, input.disclosure.source_expiry)?;
		self.state_expiry = Some(match self.state_expiry {
			Some(old) => intersect_expiry(old, expiry),
			None => expiry,
		});
		Ok(())
	}
	fn recover(&mut self, prior: RecoveredAttempt, request: &PreparedRequest) -> Result<()> {
		validate_recovered_answers(&prior, request)?;
		self.evidence = Some(recovered_attempt_evidence(&prior));
		match prior.status {
			AttemptStatus::Answered => {
				self.answers = prior.answers.expect("validated answered attempt");
				Ok(())
			}
			AttemptStatus::Failed => Err(Error::Invalid(
				"recovered decision attempt has invalid answers".into(),
			)),
			// A charged attempt whose result is unknown is never dispatched
			// again in this decision; the Run pauses, and a resume starts a
			// new decision in the next cycle.
			AttemptStatus::Uncertain | AttemptStatus::NotDispatched => Err(Error::Context(
				aidash_domain::context::recovery::Failure::DeciderUnavailable,
			)),
		}
	}
}

pub(super) fn attempt_evidence(permit: &DispatchPermit, status: AttemptStatus) -> AttemptEvidence {
	AttemptEvidence {
		provider_report: AttemptProviderReport::Unknown,
		id: permit.record.attempt,
		request_digest: permit.record.request_digest.clone(),
		questions: permit.record.questions.clone(),
		question_digest: permit.record.question_digest.clone(),
		status,
		owner_receipts: permit.owner_receipts.clone(),
	}
}

/// Recovered facts must come from the durable attempt, never from a new provider request.
pub(super) fn recovered_attempt_evidence(prior: &RecoveredAttempt) -> AttemptEvidence {
	let mut evidence = attempt_evidence(&prior.permit, prior.status);
	evidence.provider_report = prior.provider_report.clone();
	evidence
}

impl DecisionGate<'_> {
	/// One batch on one Route. `route` holds the Binding restrictions with the
	/// Route's own threshold. Each batch starts a fresh `refusal_note` and
	/// checks the parent's expected Visibility Epoch (ADR 0153, ADR 0234).
	#[allow(clippy::too_many_arguments)]
	pub(super) async fn dispatch_batch(
		&self,
		outside: &mut crate::OutsideTx,
		expected_epoch: Option<crate::task_group::ExpectedVisibilityEpoch>,
		request: &PreparedRequest,
		record: &DispatchRecord,
		recovered: &[RecoveredAttempt],
		input: &Evaluation<'_>,
		config: &DeciderConfig,
		route: &Restrictions,
	) -> crate::task_group::IsolatedOutput<BatchResult> {
		let run = crate::authorization::refusal_note::scoped(async {
			let mut batch = BatchResult::default();
			let mut origin = Reason::AuthorityFailure;
			let result = async {
				let current = self
					.authority
					.check(
						input.boundary,
						&input.decider.pin,
						&input.disclosure.sources,
					)
					.await?;
				batch.approve(current, input, config, route)?;
				if input
					.disclosure
					.source_expiry
					.is_some_and(|deadline| deadline <= self.journal.now())
				{
					return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
				}
				if let Some(prior) = recovered
					.iter()
					.find(|prior| prior.permit.record.attempt == record.attempt)
				{
					origin = if prior.status == AttemptStatus::Failed {
						Reason::InvalidAnswers
					} else {
						Reason::JournalFailure
					};
					return batch.recover(prior.clone(), request);
				}
				origin = Reason::ProviderFailure;
				let transport = self
					.provider
					.prepare(outside, record.route as usize, request, record.attempt)
					.await?;
				origin = Reason::JournalFailure;
				let permit = match self.journal.reserve(outside, record).await? {
					Reservation::Fresh(permit) => {
						validate_permit(record, &permit, false)?;
						permit
					}
					Reservation::Recovered(prior) => {
						validate_permit(record, &prior.permit, true)?;
						if prior.status == AttemptStatus::Failed {
							origin = Reason::InvalidAnswers;
						}
						return batch.recover(prior, request);
					}
				};
				batch.evidence = Some(attempt_evidence(&permit, AttemptStatus::NotDispatched));
				origin = Reason::AuthorityFailure;
				// Reservation may wait on remote owners. Recheck after that await, and make
				// the live deadline check after the authority await immediately before I/O.
				let approval = self
					.authority
					.check(
						input.boundary,
						&input.decider.pin,
						&input.disclosure.sources,
					)
					.await
					.and_then(|current| batch.approve(current, input, config, route))
					.and_then(|()| {
						if input
							.disclosure
							.source_expiry
							.is_some_and(|deadline| deadline <= self.journal.now())
						{
							Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged))
						} else {
							Ok(())
						}
					});
				if let Err(error) = approval {
					if self
						.journal
						.finish_attempt(outside, &permit, None, AttemptStatus::NotDispatched)
						.await
						.is_err()
					{
						batch.evidence.as_mut().unwrap().status = AttemptStatus::Uncertain;
					}
					return Err(error);
				}
				origin = Reason::InvalidAnswers;
				let reported = transport.dispatch_reported(outside).await;
				reported
					.provider_report
					.validate_route(&config.routes[record.route as usize])?;
				let (status, answers, failure) = match reported.result {
					Ok(answers) if validate_answers(&request.questions, &answers).is_ok() => {
						(AttemptStatus::Answered, Some(answers), None)
					}
					Ok(_) | Err(DispatchError::InvalidAnswers) => (
						AttemptStatus::Failed,
						None,
						Some((
							Reason::InvalidAnswers,
							Error::Invalid("invalid decision answers".into()),
							true,
						)),
					),
					Err(DispatchError::ProviderFailure(error)) => (
						AttemptStatus::Uncertain,
						None,
						Some((
							Reason::ProviderFailure,
							match error {
								Error::Upstream(_)
								| Error::Internal(_)
								| Error::Unavailable(_)
								| Error::ProviderRejected {
									status: 429 | 502..=504,
									..
								} => Error::DeciderOutage,
								_ => Error::Invalid("decision provider request failed".into()),
							},
							true,
						)),
					),
					// The provider answered with a refusal, so nothing was decided,
					// and every other Route would be refused alike.
					Err(DispatchError::Refused(status)) => (
						AttemptStatus::Failed,
						None,
						Some((
							Reason::ProviderFailure,
							Error::Invalid(format!("decision provider refused with HTTP {status}")),
							false,
						)),
					),
				};
				batch.evidence.as_mut().unwrap().status = status;
				origin = Reason::JournalFailure;
				if let Err(error) = self
					.journal
					.finish_reported_attempt(
						outside,
						&permit,
						answers.as_ref(),
						status,
						&reported.provider_report,
					)
					.await
				{
					batch.evidence.as_mut().unwrap().status = AttemptStatus::Uncertain;
					return Err(error);
				}
				batch.evidence.as_mut().unwrap().provider_report = reported.provider_report;
				batch.answers = answers.unwrap_or_default();
				if let Some((reason, error, next_route)) = failure {
					origin = reason;
					batch.next_route = next_route;
					return Err(error);
				}
				Ok(())
			}
			.await;
			if let Err(error) = result {
				batch.failure = Some((error_reason(&error, origin), error));
			}
			batch
		});
		let ((value, refusal_note), visibility_stale) = match expected_epoch {
			Some(epoch) => crate::task_group::visibility::scope_expected_epoch(epoch, run).await,
			None => {
				let output = run.await;
				(
					output,
					crate::task_group::visibility::current_epoch_is_stale(),
				)
			}
		};
		crate::task_group::IsolatedOutput {
			value,
			refusal_note,
			visibility_stale,
		}
	}
}
