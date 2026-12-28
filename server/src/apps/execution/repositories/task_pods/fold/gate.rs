//! Capture immutable Fold inputs before verification. Only the completing
//! transaction can promote the staged versions, after comparing both sides.
use super::*;
use crate::{
	apps::execution::{
		models::{CompletionReviewRecord as Review, FoldVerificationRecord as Attempt},
		repositories::completion_reviews as reviews,
	},
	apps::workspaces::repositories::fold_policy,
	federation::Home,
};
use aidash_application::{
	OutsideTx,
	ports::execution::{
		CompletionReviewDecisionState as Decision, PreCompletionOutcome as Outcome,
	},
};
use aidash_domain::{Run, scratch::FoldVerificationPolicy};

pub(crate) async fn decision(
	outside: &mut OutsideTx,
	home: &Home,
	run: &Run,
	id: Uuid,
) -> Result<Decision> {
	let scope = home.tenancy(outside).await?;
	let row = home
		.federation
		.store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			reviews::lookup(tx, run, id).await
		})
		.await?;
	Ok(match row.status.as_str() {
		"approved" => Decision::Approved,
		"changes_requested" => Decision::ChangesRequested {
			feedback: row
				.detail
				.ok_or_else(|| Error::Internal("missing reviewer feedback".into()))?,
		},
		"retired" => Decision::ChangesRequested {
			feedback: row.detail.unwrap_or_else(|| {
				"Completion Review was superseded; re-evaluate before completing.".into()
			}),
		},
		_ => Decision::Pending,
	})
}

struct CandidateInputs {
	source: Option<Inputs>,
	parent: Option<Inputs>,
	siblings: Vec<stint::ChildInput>,
	base: SpaceBaseVersion,
}

/// What a Layer holds now, read from the copy `copy` or a later one. `None`
/// while that copy, or its tree, is on its way.
async fn observe(
	tx: &mut Transaction,
	rows: &lifecycle::Rows,
	copy: Uuid,
) -> Result<Option<Source>> {
	let layer = &rows.layer;
	if layer.has_volume && rows.pod.as_ref().is_some_and(live) {
		lifecycle::apply(tx, layer.id, &Event::IdleStop, Utc::now()).await?;
		inherit::request_fresh_copy(tx, layer, copy).await?;
		return Ok(None);
	}
	let patch = match layer.patch_version_id {
		Some(id) => Some(stint::version(tx, id).await?),
		None => None,
	};
	if let Some(saved) = selected(rows, copy)? {
		return match read::tree_of(&mut **tx, saved.id)
			.await?
			.ok_or(Error::TransactionPending)?
		{
			TreeStatus::Ready(tree) => Ok(Some(Source::Saved {
				uninstalled: boot_patch::uninstalled(layer, &tree)?,
				tree: Box::new(tree),
				patch,
			})),
			TreeStatus::NotRequested => {
				inherit::request(tx, layer.id, saved.id).await?;
				Ok(None)
			}
			TreeStatus::Pending => Ok(None),
			TreeStatus::QuotaBlocked => {
				Err(Error::Conflict("Fold checkpoint quota exhausted".into()))
			}
			TreeStatus::Failed(e) => Err(Error::Conflict(e.detail)),
		};
	}
	if awaits_copy(layer) {
		inherit::request_fresh_copy(tx, layer, copy).await?;
		return Ok(None);
	}
	if let Some(cause) = forfeited(layer) {
		return Err(Error::Conflict(cause.reason()));
	}
	Ok(Some(patch.map_or(Source::Nothing, Source::Patch)))
}

async fn rows(tx: &mut Transaction, space: Uuid, task: Uuid) -> Result<Option<lifecycle::Rows>> {
	match locked_source(tx, space, task, None).await? {
		Some(layer) => lifecycle::load(tx, layer.id).await,
		None => Ok(None),
	}
}

/// The inputs of the Fold that `task`'s completion `message` will run, and of
/// the Layer or Space Base it goes to. The Fold reads the copy named after the
/// completion, so every look at the same completion reads the same one.
async fn snapshot(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	task: &Task,
	parent: Option<&Task>,
	message: Uuid,
) -> Result<Option<CandidateInputs>> {
	let base = bases::current_version(&mut **tx, space)
		.await?
		.ok_or(Error::TransactionPending)?;
	if !unfolded_children(tx, space, task.id).await?.is_empty() {
		return Ok(None);
	}
	let waiting = stint::pending(tx, space, task.id).await?;
	let mut own = rows(tx, space, task.id).await?;
	if own.is_none() && !waiting.is_empty() {
		let layer = new_layer(
			Uuid::new_v4(),
			tenant,
			space,
			task.id,
			SpaceAncestor::current(tx, &base).await?,
			&base,
			None,
			0,
		);
		let layer = lifecycle::insert_without_volume(tx, layer).await?;
		own = lifecycle::load(tx, layer.id).await?;
	}
	let source = if let Some(own) = own {
		let Some(source) = observe(tx, &own, message).await? else {
			return Ok(None);
		};
		if matches!(source, Source::Nothing) && waiting.is_empty() {
			None
		} else {
			Some(
				capture(
					tx,
					task.clone(),
					&own.layer,
					source,
					base.clone(),
					&waiting,
					None,
				)
				.await?,
			)
		}
	} else {
		None
	};
	let mut siblings = Vec::new();
	let mut target = None;
	if let Some(parent) = parent {
		let pending = stint::pending(tx, space, parent.id).await?;
		if let Some(rows) = rows(tx, space, parent.id).await? {
			let copy = Uuid::new_v5(&message, rows.layer.id.as_bytes());
			let Some(source) = observe(tx, &rows, copy).await? else {
				return Ok(None);
			};
			target = Some(
				capture(
					tx,
					parent.clone(),
					&rows.layer,
					source,
					base.clone(),
					&pending,
					None,
				)
				.await?,
			);
		} else {
			siblings = stint::child_inputs(tx, &pending).await?;
		}
	}
	Ok(Some(CandidateInputs {
		source,
		parent: target,
		siblings,
		base,
	}))
}

pub(crate) struct Prepared {
	folded: Option<Folded>,
	parent: Option<Inputs>,
	siblings: Vec<stint::ChildInput>,
	parent_task: Option<Task>,
	base: SpaceBaseVersion,
	/// The Completion Message the candidate was prepared for.
	message: Uuid,
	pub(crate) review: Option<Uuid>,
}

impl Prepared {
	fn same_inputs(&self, now: &CandidateInputs) -> bool {
		now.base.id == self.base.id
			&& stint::same_children(&self.siblings, &now.siblings)
			&& same(self.parent.as_ref(), now.parent.as_ref())
			&& same(self.folded.as_ref().map(|f| &f.inputs), now.source.as_ref())
	}
	pub(crate) async fn release(self) {
		if let Some(stage) = self.folded.and_then(|f| f.staged) {
			stage.release().await
		}
	}
	pub(crate) async fn lock(&self, tx: &mut Transaction) -> Result<()> {
		if let Some(stage) = self.folded.as_ref().and_then(|f| f.staged.as_ref()) {
			stage.lock(tx).await?
		}
		Ok(())
	}
	pub(crate) async fn commit(
		&self,
		store: &Store,
		tx: &mut Transaction,
		task: &Task,
		completion: &mut Completion,
	) -> Result<()> {
		if completion.failed() {
			return Ok(());
		}
		let space = self.base.scratch_space_id;
		let tenant = &self.base.tenant;
		let mut locked = Locked::borrow(tx, tenant, space).await?;
		let tx = locked.tx();
		if let Some(id) = self.review {
			let row = reviews::read(tx.as_mut(), id).await?;
			if row.status != "approved" || row.root_task_id != task.id {
				return Err(Error::TransactionPending);
			}
		}
		let now = snapshot(
			tx,
			tenant,
			space,
			task,
			self.parent_task.as_ref(),
			self.message,
		)
		.await?
		.ok_or(Error::TransactionPending)?;
		if !self.same_inputs(&now) {
			return Err(Error::TransactionPending);
		}
		if let Some(folded) = &self.folded {
			let rows = lifecycle::load(tx, folded.inputs.layer)
				.await?
				.ok_or(Error::TransactionPending)?;
			if !rows.layer.fold_pending {
				return Err(Error::TransactionPending);
			}
			let waiting = stint::pending(tx, space, task.id).await?;
			record(tx, tenant, space, rows, waiting, folded).await?;
			settle_item(store, tx, task).await?;
			*completion = recorded_completion(tx, task.id)
				.await?
				.ok_or(Error::TransactionPending)?;
		}
		Ok(())
	}
}

fn same(a: Option<&Inputs>, b: Option<&Inputs>) -> bool {
	match (a, b) {
		(None, None) => true,
		(Some(a), Some(b)) => a.same(b),
		_ => false,
	}
}

async fn parent_files(draft: &mut Draft, inputs: &Inputs) -> Result<(Files, BTreeSet<String>)> {
	let lower = draft.files(&inputs.lower).await?;
	let (mut files, special) = match &inputs.source {
		Source::Saved {
			tree, uninstalled, ..
		} => {
			let upper = read::upper_manifest(draft.blobs(), draft.tenant(), tree).await?;
			let work = effective_work(
				draft,
				&lower,
				inputs.inherited.as_ref(),
				&upper,
				uninstalled.as_ref(),
			)
			.await?;
			(work.files, work.special)
		}
		Source::Patch(v) => {
			recovered_work(draft, lower, Some(v), inputs.inherited.as_ref()).await?
		}
		Source::Nothing => (lower, BTreeSet::new()),
	};
	stint::merge_children(draft, &inputs.children, &mut files, &special).await?;
	Ok((files, special))
}

impl Prepared {
	async fn union(&self, draft: &mut Draft) -> Result<(Files, Files, Option<String>)> {
		let (target, special) = if let Some(parent) = &self.parent {
			parent_files(draft, parent).await?
		} else {
			let mut files = draft.files(&self.base).await?;
			stint::merge_children(draft, &self.siblings, &mut files, &BTreeSet::new()).await?;
			(files, BTreeSet::new())
		};
		let mut union = target.clone();
		let mut failure = None;
		if let Some(folded) = &self.folded {
			failure = folded.result.withheld().map(str::to_owned);
			if let Some(publication) = &folded.published {
				if self.parent_task.is_some() {
					let lower = draft.files(&folded.inputs.lower).await?;
					let conflicts = stint::reconcile(
						draft,
						&lower,
						&publication.version.files,
						&mut union,
						false,
						&special,
					)
					.await?;
					if !conflicts.is_empty() {
						failure = Some(format!("Parent merge conflicts: {conflicts:?}"))
					}
				} else {
					union = (*publication.version.files).clone()
				}
			}
		}
		Ok((target, union, failure))
	}
}

// The partial unique index fences different workers and different Nodes.
// Never erase an expired verifying row that may have dispatched a paid Judge;
// hold it as `held_unknown` so unknown dispatch never triggers a second charge.
async fn reserve(
	tx: &mut Transaction,
	run: &Run,
	prepared: &Prepared,
	digest: &str,
) -> Result<(Attempt, String)> {
	let now = Utc::now();
	let space = prepared.base.scratch_space_id;
	let (kind, target) = prepared
		.parent_task
		.as_ref()
		.map_or(("space_base", space), |t| ("task_layer", t.id));
	let replay_key = sha(format!(
		"{}:{kind}:{target}:{}:{}:{}:{digest}",
		prepared.base.tenant,
		run.task_id,
		run.id,
		run.completion_key()
	)
	.as_bytes())
	.to_string();
	let existing_target = Attempt::objects()
		.filter(Attempt::field_target_id().eq(target))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	for mut row in existing_target {
		if row.status == "held_unknown" {
			return Err(Error::Conflict(
				"Fold Verification paid Judge outcome is unknown; awaiting reconciliation".into(),
			));
		}
		if row.status == "verifying" {
			if row.updated_at + chrono::Duration::minutes(16) > now {
				return Err(Error::TransactionPending);
			}
			if row.judge_attempt_id.is_some() {
				row.status = "held_unknown".into();
				row.failure_kind = Some("unknown_dispatch".into());
				row.detail =
					Some("Fold Verification judge outcome unknown; awaiting reconciliation".into());
				row.updated_at = now;
				Attempt::objects()
					.save_with_executor(&mut **tx, &row)
					.await
					.map_err(DbError::from)?;
				return Err(Error::Conflict(
					"Fold Verification paid Judge outcome is unknown; awaiting reconciliation"
						.into(),
				));
			}
			Attempt::objects()
				.delete_with_executor(&mut **tx, row.id)
				.await
				.map_err(DbError::from)?;
		}
	}
	let previous = Attempt::objects()
		.filter(Attempt::field_task_id().eq(run.task_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let count = previous
		.iter()
		.filter(|a| a.status == "reconcile" || a.status == "escalated")
		.count();
	let row = Attempt {
		id: Uuid::new_v4(),
		tenant: prepared.base.tenant.clone(),
		scratch_space_id: space,
		target_kind: kind.into(),
		target_id: target,
		task_id: run.task_id,
		run_id: Some(run.id),
		status: "verifying".into(),
		completion_key: run.completion_key(),
		attempt_count: i32::try_from(count + 1).unwrap_or(i32::MAX),
		target_version_id: Some(prepared.base.id),
		candidate_digest: Some(digest.into()),
		command_passed: None,
		command_exit_code: None,
		integration_verdict: None,
		failure_kind: None,
		judge_attempt_id: None,
		judge_request_digest: None,
		judge_replay_key: None,
		detail: None,
		created_at: now,
		updated_at: now,
	};
	Attempt::objects()
		.insert_with_executor(&mut **tx, &row)
		.await
		.map_err(DbError::from)?;
	Ok((row, replay_key))
}

fn failed(attempt: i32, detail: String) -> Outcome {
	if attempt >= 3 {
		Outcome::Escalated { detail }
	} else {
		Outcome::Reconcile { feedback: detail }
	}
}

async fn existing(tx: &mut Transaction, run: &Run) -> Result<Option<Review>> {
	Ok(Review::objects()
		.filter(Review::field_run_id().eq(run.id))
		.filter(Review::field_completion_key().eq(run.completion_key()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop())
}

struct Gate<'a> {
	home: &'a Home,
	run: &'a Run,
	completion: &'a Completion,
	scope: TenancyScope,
	thread: aidash_domain::Thread,
	review: bool,
	policy: Option<FoldVerificationPolicy>,
	approved: Option<Review>,
}

impl Gate<'_> {
	async fn evaluate(&self, outside: &mut OutsideTx, candidate: &Prepared) -> Result<Outcome> {
		let store = &self.home.federation.store;
		let tenant = &candidate.base.tenant;
		let mut draft = Draft::new(store, tenant).await?;
		let (target, union, conflict) = candidate.union(&mut draft).await?;
		let manifest = SpaceBaseManifest::new(union.clone())?;
		let digest = sha(&serde_json::to_vec(&(
			sha(&manifest.canonical_bytes()).to_string(),
			&self.policy,
		))?)
		.to_string();
		if self.approved.as_ref().is_some_and(|r| {
			r.verified_space_base_version_id == Some(candidate.base.id)
				&& r.candidate_digest.as_deref() == Some(digest.as_str())
		}) && conflict.is_none()
		{
			return Ok(Outcome::Proceed);
		}
		let replayed_pass = if conflict.is_none() {
			store
				.control_pool
				.scoped_with(outside, &self.scope, async |tx| {
					Ok(Attempt::objects()
						.filter(Attempt::field_run_id().eq(Some(self.run.id)))
						.filter(Attempt::field_completion_key().eq(self.run.completion_key()))
						.all_with_executor(&mut **tx)
						.await
						.map_err(DbError::from)?
						.into_iter()
						.any(|a| {
							a.status == "passed"
								&& a.candidate_digest.as_deref() == Some(digest.as_str())
						}))
				})
				.await?
		} else {
			false
		};
		let mut failure = conflict.clone();
		let mut public_summary = conflict
			.as_ref()
			.map(|_| "Parent merge conflict detected".to_owned());
		let mut failure_kind = conflict.as_ref().map(|_| "merge_conflict");
		let mut attempt = None;
		if !replayed_pass && (self.policy.is_some() || failure.is_some()) {
			attempt = Some(
				store
					.control_pool
					.scoped_with(outside, &self.scope, async |tx| {
						let mut locked =
							Locked::borrow(tx, tenant, self.thread.scratch_space_id).await?;
						reserve(locked.tx(), self.run, candidate, &digest).await
					})
					.await?,
			);
		}
		if let (Some(policy), Some((row, replay_key))) = (
			self.policy
				.as_ref()
				.filter(|_| failure.is_none() && !replayed_pass),
			attempt.as_mut(),
		) {
			let verification_id = row.id;
			let result = outside
				.deadline(std::time::Duration::from_secs(900))
				.run(Box::pin(verification::verify(
					outside,
					&self.home.federation,
					self.run,
					&draft,
					policy,
					&target,
					&union,
					verification_id,
					replay_key,
				)))
				.await;
			match result {
				Ok(Ok(verification::VerifyOutcome::Passed {
					command_passed,
					verdict,
				})) => {
					row.command_passed = command_passed;
					row.integration_verdict =
						serde_json::to_value(verdict)?.as_str().map(str::to_owned);
				}
				Ok(Ok(verification::VerifyOutcome::ObservationGap {
					command_passed,
					detail,
				})) => {
					store
						.control_pool
						.scoped_with(outside, &self.scope, async |tx| {
							let mut locked =
								Locked::borrow(tx, tenant, self.thread.scratch_space_id).await?;
							let db = locked.tx();
							if let Some(mut saved) = Attempt::objects()
								.filter(Attempt::field_id().eq(verification_id))
								.all_with_executor(&mut **db)
								.await
								.map_err(DbError::from)?
								.pop()
							{
								saved.status = "held_unknown".into();
								saved.failure_kind = Some("observation_gap".into());
								saved.command_passed = command_passed;
								saved.integration_verdict = Some("observation_gap".into());
								saved.detail = Some(detail);
								saved.updated_at = Utc::now();
								Attempt::objects()
									.save_with_executor(&mut **db, &saved)
									.await
									.map_err(DbError::from)?;
							}
							Ok(())
						})
						.await?;
					return Err(Error::Conflict(
						"Fold Verification integration judge reported observation_gap; awaiting decision/reconciliation"
							.into(),
					));
				}
				Ok(Ok(verification::VerifyOutcome::SemanticFailure {
					failure_kind: kind,
					command_passed,
					command_exit_code,
					verdict,
					detail,
					public_summary: summary,
				})) => {
					row.command_passed = command_passed;
					row.command_exit_code = command_exit_code;
					row.integration_verdict =
						serde_json::to_value(verdict)?.as_str().map(str::to_owned);
					failure_kind = Some(kind);
					failure = Some(detail);
					public_summary = Some(summary);
				}
				// Infrastructure, budget, and authority failures are NEVER semantic
				// failures and must not consume a correction Stint. Hold any row that
				// durably reserved a paid Judge attempt; release only undispatched rows.
				Ok(Err(error)) => {
					let hold = store
						.control_pool
						.scoped_with(outside, &self.scope, async |tx| {
							let mut locked =
								Locked::borrow(tx, tenant, self.thread.scratch_space_id).await?;
							let db = locked.tx();
							if let Some(mut saved) = Attempt::objects()
								.filter(Attempt::field_id().eq(verification_id))
								.all_with_executor(&mut **db)
								.await
								.map_err(DbError::from)?
								.pop()
							{
								if saved.judge_attempt_id.is_some() {
									saved.status = "held_unknown".into();
									saved.failure_kind = Some("unknown_dispatch".into());
									saved.detail = Some(
										"Fold Verification judge outcome unknown; awaiting reconciliation"
											.into(),
									);
									saved.updated_at = Utc::now();
									Attempt::objects()
										.save_with_executor(&mut **db, &saved)
										.await
										.map_err(DbError::from)?;
									return Ok(true);
								}
								Attempt::objects()
									.delete_with_executor(&mut **db, saved.id)
									.await
									.map_err(DbError::from)?;
							}
							Ok(false)
						})
						.await?;
					if hold {
						return Err(Error::Conflict(
							"Fold Verification paid Judge outcome is unknown; awaiting reconciliation"
								.into(),
						));
					}
					return Err(error);
				}
				Err(_) => {
					let hold = store
						.control_pool
						.scoped_with(outside, &self.scope, async |tx| {
							let mut locked =
								Locked::borrow(tx, tenant, self.thread.scratch_space_id).await?;
							let db = locked.tx();
							if let Some(mut saved) = Attempt::objects()
								.filter(Attempt::field_id().eq(verification_id))
								.all_with_executor(&mut **db)
								.await
								.map_err(DbError::from)?
								.pop()
							{
								if saved.judge_attempt_id.is_some() {
									saved.status = "held_unknown".into();
									saved.failure_kind = Some("unknown_dispatch".into());
									saved.detail = Some(
										"Fold Verification judge timed out; awaiting reconciliation"
											.into(),
									);
									saved.updated_at = Utc::now();
									Attempt::objects()
										.save_with_executor(&mut **db, &saved)
										.await
										.map_err(DbError::from)?;
									return Ok(true);
								}
								Attempt::objects()
									.delete_with_executor(&mut **db, saved.id)
									.await
									.map_err(DbError::from)?;
							}
							Ok(false)
						})
						.await?;
					if hold {
						return Err(Error::Conflict(
							"Fold Verification paid Judge timed out; awaiting reconciliation"
								.into(),
						));
					}
					return Err(Error::TransactionPending);
				}
			}
		}
		// Rebase only the child's immutable lower. The physical upper,
		// uninstalled patch, retained files and child results are untouched.
		// The normal Stint rebase handles Space Base advances for roots.
		let retry_lower = if candidate.parent_task.is_some()
			&& candidate.folded.is_some()
			&& failure.is_some()
			&& attempt
				.as_ref()
				.is_some_and(|(row, _)| row.attempt_count < 3)
		{
			let version = draft.version(target)?;
			let stage = draft
				.stage(Purpose::StintRebase, BTreeSet::new(), "missing parent file")
				.await?;
			Some((version, stage))
		} else {
			None
		};
		let result = store
			.control_pool
			.scoped_with(outside, &self.scope, async |tx| {
				if let Some((_, stage)) = &retry_lower {
					stage.lock(tx).await?
				}
				let mut locked = Locked::borrow(tx, tenant, self.thread.scratch_space_id).await?;
				let db = locked.tx();
				let mut count = 1;
				if let (Some((version, stage)), Some(folded)) = (&retry_lower, &candidate.folded) {
					let now = snapshot(
						db,
						tenant,
						self.thread.scratch_space_id,
						&folded.inputs.task,
						candidate.parent_task.as_ref(),
						candidate.message,
					)
					.await?
					.ok_or(Error::TransactionPending)?;
					if !candidate.same_inputs(&now) {
						return Err(Error::TransactionPending);
					}
					let mut layer = lifecycle::load(db, folded.inputs.layer)
						.await?
						.ok_or(Error::TransactionPending)?
						.layer;
					stage.promote(db).await?;
					layer.base_version_id = version
						.record(db, tenant, self.thread.scratch_space_id)
						.await?
						.id;
					layer.space_ancestor_id = Some(candidate.base.id);
					layer.space_ancestor_seq =
						SpaceAncestor::current(db, &candidate.base).await?.seq;
					TaskLayer::objects()
						.save_with_executor(&mut **db, &layer)
						.await
						.map_err(DbError::from)?;
				}

				if let Some((mut row, _)) = attempt {
					count = row.attempt_count;
					row.updated_at = Utc::now();
					row.status = match &failure {
						None => "passed",
						Some(_) if count < 3 => "reconcile",
						Some(_) => "escalated",
					}
					.into();
					row.failure_kind = failure_kind.map(str::to_owned);
					row.detail = failure.clone();
					Attempt::objects()
						.save_with_executor(&mut **db, &row)
						.await
						.map_err(DbError::from)?;
				}
				let outcome = match (&self.approved, failure) {
					(Some(review), Some(detail)) => {
						let safe_detail = public_summary.as_deref().unwrap_or(&detail);
						reviews::repark(db, review.id, conflict.is_some(), safe_detail).await?;
						Outcome::CompletionReview {
							review_id: review.id,
						}
					}
					(_, Some(detail)) => failed(
						count,
						format!("Target base {}. {detail}", candidate.base.id),
					),
					(None, None) if self.review => {
						let review_id = reviews::open(
							db,
							tenant,
							self.run,
							&self.thread,
							self.completion,
							Some(candidate.base.id),
							Some(digest),
							candidate.folded.as_ref().map(Folded::outcome_delta),
						)
						.await?;
						Outcome::CompletionReview { review_id }
					}
					_ => Outcome::Proceed,
				};
				Ok(outcome)
			})
			.await;
		if let Some((_, stage)) = retry_lower {
			stage.release().await
		}
		result
	}
}

pub(crate) async fn prepare(
	outside: &mut OutsideTx,
	home: &Home,
	run: &Run,
	completion: &Completion,
) -> Result<(Outcome, Option<Prepared>)> {
	// Remote Runs cannot read the Home's Completion Review policy or human
	// decisions; Home enforces the gate authoritatively in
	// `identity/repositories/remote_commands/effects.rs` (`Effect::Complete`).
	if !home.local()
		|| completion.failed()
		|| completion.outcome == Some(aidash_domain::goal::TaskOutcome::CouldNot)
	{
		return Ok((Outcome::Proceed, None));
	}
	let store = &home.federation.store;
	let scope = home.tenancy(outside).await?;
	let ((review, policy, thread), approved, prior) = store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			let mut policy = fold_policy::resolve(tx, run).await?;
			let tenant = scope
				.tenant_name()
				.ok_or_else(|| Error::Internal("missing tenant for Fold".into()))?
				.as_str();
			if !policy.0 {
				policy.0 = crate::apps::drives::jobs::review::has_held(tx.as_mut(), tenant, run.id)
					.await?;
			}
			let approved = existing(tx, run).await?.filter(|r| r.status != "retired");
			let prior = if policy.0 || policy.1.is_some() {
				let rows = Attempt::objects()
					.filter(Attempt::field_run_id().eq(Some(run.id)))
					.filter(Attempt::field_completion_key().eq(run.completion_key()))
					.all_with_executor(&mut **tx)
					.await
					.map_err(DbError::from)?;
				rows.iter()
					.find(|a| a.status == "held_unknown")
					.cloned()
					.or_else(|| {
						rows.into_iter()
							.find(|a| matches!(a.status.as_str(), "reconcile" | "escalated"))
					})
			} else {
				None
			};
			Ok((policy, approved, prior))
		})
		.await?;
	if let Some(row) = &approved
		&& row.status != "approved"
	{
		return Ok((Outcome::CompletionReview { review_id: row.id }, None));
	}
	if !review && policy.is_none() && approved.is_none() {
		return Ok((Outcome::Proceed, None));
	}
	if approved.is_none()
		&& let Some(row) = prior
	{
		if row.status == "held_unknown" {
			return Err(Error::Conflict(
				"Fold Verification paid Judge outcome is unknown; awaiting reconciliation".into(),
			));
		}
		return Ok((
			failed(row.attempt_count, row.detail.unwrap_or_default()),
			None,
		));
	}
	let tenant = scope
		.tenant_name()
		.ok_or_else(|| Error::Internal("missing tenant for Fold".into()))?
		.as_str();
	if review || approved.is_some() {
		store
			.control_pool
			.scoped_with(outside, &scope, async |tx| {
				crate::apps::drives::jobs::review::ready(tx.as_mut(), tenant, run.id).await
			})
			.await?;
	}
	let space = thread.scratch_space_id;
	let task = home.task(outside).await?;
	let message = completion.message_id;
	let mut candidate = build(outside, store, &scope, tenant, space, &task, message).await?;
	candidate.review = approved.as_ref().map(|r| r.id);
	let gate = Gate {
		home,
		run,
		completion,
		scope,
		thread,
		review,
		policy,
		approved,
	};
	match gate.evaluate(outside, &candidate).await {
		Ok(Outcome::Proceed) => Ok((Outcome::Proceed, Some(candidate))),
		result => {
			candidate.release().await;
			result.map(|outcome| (outcome, None))
		}
	}
}

pub(in crate::apps::execution::repositories::task_pods) async fn build(
	outside: &mut OutsideTx,
	store: &Store,
	scope: &TenancyScope,
	tenant: &str,
	space: Uuid,
	task: &Task,
	message: Uuid,
) -> Result<Prepared> {
	let parent_task = match task.parent_id {
		Some(id) => Some(store.task(outside, scope, id).await?),
		None => None,
	};
	bases::ensure(outside, store, tenant, space).await?;
	let captured = store
		.control_pool
		.scoped_with(outside, scope, async |tx| {
			let mut locked = Locked::borrow(tx, tenant, space).await?;
			snapshot(
				locked.tx(),
				tenant,
				space,
				task,
				parent_task.as_ref(),
				message,
			)
			.await
		})
		.await?;
	let Some(CandidateInputs {
		source,
		parent,
		siblings,
		base,
	}) = captured
	else {
		wake_checkpoint_work();
		return Err(Error::TransactionPending);
	};
	let folded = match source {
		Some(mut inputs) => {
			inputs.strict_merge = true;
			Some(compute(outside, store, tenant, inputs).await?)
		}
		None => None,
	};
	Ok(Prepared {
		folded,
		parent,
		siblings,
		parent_task,
		base,
		message,
		review: None,
	})
}
#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn two_reconciliation_stints_then_intervention() {
		for attempt in 1..=2 {
			assert_eq!(
				failed(attempt, "table totals".into()),
				Outcome::Reconcile {
					feedback: "table totals".into()
				}
			)
		}
		assert_eq!(
			failed(3, "table totals".into()),
			Outcome::Escalated {
				detail: "table totals".into()
			}
		);
	}
}
