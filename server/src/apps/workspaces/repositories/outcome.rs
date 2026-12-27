//! ADR 0271. All projections use the viewer's current authorization transaction.
//! Never serialize an execution context, agent answer or stored review snapshot.
use super::{
	card_work::{CardWork, Silence},
	conducted, goals, topology,
};
use crate::{
	Error, Result,
	apps::{
		execution::{
			models::{CompletionReviewRecord as Review, FoldVerificationRecord as Verification},
			repositories::{completion_reviews as reviews, goal_evidence},
		},
		identity::repositories::budgets::{self, Lineage},
	},
	authorization::access::Access,
	database::native,
};
use aidash_domain::{
	RunMetadata, Task, TaskStatus, budgets::Scope, nodes::NodeName, scratch::fold::FoldResult,
	threads::kanban::*,
};
use reinhardt::{
	core::exception::Error as FrameworkError,
	db::orm::Model,
	query::{
		Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query,
		QueryStatementBuilder,
	},
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) const OPEN: [&str; 3] = ["pending", "conflict", "verification_failed"];

async fn latest_review(access: &mut Access, root: &Task) -> Result<Option<Review>> {
	Ok(Review::objects()
		.filter(Review::field_tenant().eq(access.identity.tenant.clone()))
		.filter(Review::field_root_task_id().eq(root.id))
		.filter(Review::field_thread_id().eq(root.thread_id))
		.all_with_executor(access.tx.as_mut())
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.max_by_key(|r| (r.created_at, r.id)))
}

async fn actionable(access: &mut Access, review: &Review) -> Result<bool> {
	if !OPEN.contains(&review.status.as_str()) {
		return Ok(false);
	}
	access.begin_row();
	let decision = match reviews::authorize(access, review).await {
		Ok(()) => Ok(true),
		Err(Error::Conflict(_)) => Ok(false),
		Err(error) => Err(error),
	};
	Ok(matches!(
		access.classify_row(decision).await?,
		crate::authorization::access::RowVisibility::Visible
	))
}

pub(super) async fn awaiting_viewer(access: &mut Access, root: &Task) -> Result<bool> {
	if root.status.is_terminal() {
		return Ok(false);
	}
	let Some(review) = latest_review(access, root).await? else {
		return Ok(false);
	};
	actionable(access, &review).await
}

pub(crate) async fn pending(access: &mut Access) -> Result<Vec<PendingCompletionReview>> {
	let rows = native::query(
		&Query::select()
			.columns([
				("threads", "id"),
				("threads", "title"),
				("threads", "card_number"),
				("threads", "node"),
			])
			.expr_as(Expr::col(("r", "id")), Alias::new("review_id"))
			.column(("r", "created_at"))
			.from_as("execution_completion_reviews", Alias::new("r"))
			.inner_join(
				"threads",
				Expr::col(("threads", "id"))
					.equals(("r", "thread_id"))
					.and(Expr::col(("threads", "tenant")).equals(("r", "tenant"))),
			)
			.and_where(Expr::col(("r", "tenant")).eq(access.identity.tenant.clone()))
			.and_where(Expr::col(("r", "status")).is_in(OPEN))
			.and_where(Expr::col(("threads", "deleted_at")).is_null())
			.and_where(Expr::col(("threads", "closed_at")).is_null())
			.order_by(("r", "created_at"), Order::Asc)
			.order_by(("r", "id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	let mut queue = Vec::new();
	for row in rows {
		let thread_id = row.try_get("id")?;
		if !Silence::default().thread(access, thread_id).await? {
			continue;
		}
		let review_id = row.try_get("review_id")?;
		let review = reviews::read(&mut **access.tx, review_id).await?;
		if !actionable(access, &review).await? {
			continue;
		}
		let card_number = row.try_get("card_number")?;
		let Some(outcome_summary) = detail(access, thread_id, card_number).await? else {
			continue;
		};
		if outcome_summary
			.completion_review
			.as_ref()
			.map(|r| r.review_id)
			!= Some(review_id)
		{
			continue;
		}
		queue.push(PendingCompletionReview {
			review_id,
			thread_id,
			card_number,
			outcome_summary,
			node: NodeName::parse(&row.try_get::<String>("node")?)?,
			title: row.try_get("title")?,
			created_at: row.try_get("created_at")?,
		});
	}
	Ok(queue)
}

pub(super) async fn detail(
	access: &mut Access,
	thread: Uuid,
	number: Option<i64>,
) -> Result<Option<CardOutcomeSummary>> {
	let Some(root) = conducted::latest_root(access, thread).await? else {
		return Ok(None);
	};
	if !Silence::default().task(access, &root).await? {
		return Ok(None);
	}
	let team = crate::authorization::execution::conductor::saved(access, thread).await?;
	let work = CardWork::read(
		access,
		thread,
		&root,
		team.and_then(|t| t.subnode).map(|s| s.0),
	)
	.await?;
	Ok(Some(project(access, &root, &work, number, true).await?))
}

pub(super) async fn badges(
	access: &mut Access,
	root: &Task,
	work: &CardWork,
	card: &mut Card,
) -> Result<()> {
	let summary = project(access, root, work, Some(card.number), false).await?;
	let delta = summary.file_deltas;
	card.changed_file_count = Some(delta.added + delta.modified + delta.deleted);
	card.fold_status = delta.fold_status;
	card.goal_verdict = summary.goal_verdict.map(|mut verdict| {
		verdict.judge_model = None;
		verdict
	});
	card.flow_spend_nanocredits = summary.flow_spend_nanocredits;
	card.budget_limit_nanocredits = summary.budget_limit_nanocredits;
	Ok(())
}

async fn project(
	access: &mut Access,
	root: &Task,
	work: &CardWork,
	card_number: Option<i64>,
	full: bool,
) -> Result<CardOutcomeSummary> {
	let mut summary = CardOutcomeSummary {
		card_number,
		root_task_id: root.id,
		root_task_revision: root.revision,
		completion_review_enabled: false,
		goal: root.goal.clone(),
		failure_premise: None,
		file_deltas: Default::default(),
		evidence: Default::default(),
		goal_verdict: None,
		goal_reason: None,
		fold_verification: None,
		flow_spend_nanocredits: None,
		budget_limit_nanocredits: None,
		budget_scope: None,
		prior_space_base_version_id: None,
		prior_drive_versions: Vec::new(),
		completion_review: None,
	};
	if full {
		let row = native::query(
			&Query::select()
				.column(("threads", "completion_review"))
				.column(("scratch_space_settings", "settings"))
				.from("threads")
				.left_join(
					"scratch_space_settings",
					Expr::col(("scratch_space_settings", "space_id"))
						.equals(("threads", "scratch_space_id")),
				)
				.and_where(Expr::col(("threads", "id")).eq(Expr::value(root.thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&mut **access.tx)
		.await?;
		summary.completion_review_enabled = row
			.try_get::<Option<bool>>("completion_review")?
			.or(row
				.try_get::<Option<Value>>("settings")?
				.and_then(|s| s["completion_review"].as_bool()))
			.unwrap_or(false);
	}
	let mut runs = BTreeMap::new();
	let mut primary = None;
	let mut silence = Silence::default();
	let mut seen_root = false;
	let mut evidence_runs = BTreeMap::new();
	// orm-query-exception: root_execution includes incoming admissions through a subquery.
	for run in crate::database::query_as::<RunMetadata>(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from("task_executions")
			.and_where(
				Expr::col("task_id")
					.is_in(work.tasks.keys().copied().map(Expr::value))
					.or(topology::root_execution(root.id)),
			)
			.order_by("created_at", Order::Desc)
			.order_by("id", Order::Desc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?
	{
		let latest =
			!seen_root && (run.task_id == root.id || !work.tasks.contains_key(&run.task_id));
		seen_root |= latest;
		if silence.run(access, &run).await? {
			if latest {
				primary = Some(run.id);
				if let Some(cause) = &run.causes.terminal_cause {
					summary.failure_premise = serde_json::to_value(cause.kind)?
						.as_str()
						.map(str::to_owned);
				}
			}
			if latest || run.task_id != root.id {
				evidence_runs.insert(run.id, run.thread_id);
			}
			runs.insert(run.id, run.thread_id);
		}
	}
	if let Some(run) = primary {
		goal(access, root, run, &mut summary).await?;
		if full {
			for command in aidash_domain::goal::evidence::named_commands(
				root.goal.as_deref().unwrap_or_default(),
			) {
				let status =
					match goal_evidence::command_exit(access, &evidence_runs, &command).await? {
						Some(0) => {
							summary.evidence.passed += 1;
							"passed"
						}
						Some(_) => {
							summary.evidence.failed += 1;
							"failed"
						}
						None => {
							summary.evidence.pending += 1;
							"pending"
						}
					};
				if summary.evidence.details.len() < 8 {
					summary
						.evidence
						.details
						.push(format!("{command} ({status})"));
				}
			}
		}
		if let Some(review) = latest_review(access, root).await?
			&& review.run_id == run
			&& reviews::readable(access, &review).await?
		{
			let review_card = reviews::card(&review)?;
			if OPEN.contains(&review.status.as_str()) {
				if let Some(snapshot) = &review.outcome_snapshot {
					summary.file_deltas = delta_from(&snapshot.0)?;
				}
				crate::apps::drives::jobs::review::project(access, &review, &mut summary).await?;
				summary.prior_space_base_version_id = review.prior_space_base_version_id;
				summary.file_deltas.fold_status = Some(match review_card.status {
					CompletionReviewStatus::Conflict => CardFoldStatus::Conflict,
					CompletionReviewStatus::VerificationFailed => CardFoldStatus::Refused,
					_ => CardFoldStatus::PendingReview,
				});
			}
			summary.completion_review = Some(review_card);
		}
		verification(access, root, run, &mut summary).await?;
		spend(access, run, &runs, &mut summary).await?;
	}
	if primary.is_some() || !seen_root {
		completion(access, root, &mut summary).await?;
	}
	if !runs.is_empty() {
		drives(access, &runs, &mut summary).await?;
	}
	if root.status == TaskStatus::Failed && summary.failure_premise.is_none() {
		summary.failure_premise = Some("Task failed".into());
	}
	Ok(summary)
}

fn delta_from(value: &Value) -> Result<CardFileDeltaSummary> {
	Ok(
		serde_json::from_value::<Option<CardFileDeltaSummary>>(value["card_file_deltas"].clone())?
			.unwrap_or_default(),
	)
}

async fn completion(
	access: &mut Access,
	root: &Task,
	summary: &mut CardOutcomeSummary,
) -> Result<()> {
	let Some(id) = goals::completion_message_id(&mut **access.tx, root).await? else {
		return Ok(());
	};
	let message = crate::apps::workspaces::models::Message::objects()
		.filter(crate::apps::workspaces::models::Message::field_id().eq(id))
		.all_with_executor(access.tx.as_mut())
		.await
		.map_err(FrameworkError::from)?
		.pop();
	if let Some(message) = message
		&& let Some(receipt) = message.completion.clone()
		&& access.message_visible(&message.into()).await?
	{
		let value = &receipt.0;
		summary.file_deltas = delta_from(value)?;
		summary.prior_space_base_version_id =
			serde_json::from_value(value["prior_space_base_version_id"].clone())?;
		if let Some(fold) = serde_json::from_value::<Option<FoldResult>>(value["fold"].clone())? {
			summary.file_deltas.fold_status = Some(match fold {
				FoldResult::Published => CardFoldStatus::Published,
				FoldResult::Conflict(_) => CardFoldStatus::Conflict,
				FoldResult::Refused(_) => CardFoldStatus::Refused,
				FoldResult::ParticipantFailed(_) => CardFoldStatus::ParticipantFailed,
			});
			if let Some(reason) = fold.withheld() {
				summary.failure_premise = Some(reason.to_owned());
			}
		}
		if let Some(failure) = value["harness_failure"].as_str() {
			summary.failure_premise = Some(failure.to_owned());
		}
	}
	Ok(())
}

async fn verification(
	access: &mut Access,
	root: &Task,
	run: Uuid,
	summary: &mut CardOutcomeSummary,
) -> Result<()> {
	let Some(record) = Verification::objects()
		.filter(Verification::field_tenant().eq(access.identity.tenant.clone()))
		.filter(Verification::field_task_id().eq(root.id))
		.all_with_executor(access.tx.as_mut())
		.await
		.map_err(FrameworkError::from)?
		.into_iter()
		.filter(|r| r.run_id.is_none_or(|id| id == run))
		.max_by_key(|r| (r.updated_at, r.created_at, r.id))
	else {
		return Ok(());
	};
	if summary.file_deltas.fold_status.is_none() {
		summary.file_deltas.fold_status = match record.status.as_str() {
			"verifying" => Some(CardFoldStatus::Verifying),
			"reconcile" | "escalated" => Some(CardFoldStatus::Refused),
			_ => None,
		};
	}
	// Never expose raw command stdout/stderr or unverified diagnostic text in
	// Card/DecisionQueue projections without independent source authorization.
	let safe_detail = match record.failure_kind.as_deref() {
		Some("semantic_command") => Some(match record.command_exit_code {
			Some(code) => format!("Verification command exited with code {code}"),
			None => "Verification command failed".into(),
		}),
		Some("semantic_judge") => Some(match record.integration_verdict.as_deref() {
			Some(verdict) => format!("Integration judge returned {verdict}"),
			None => "Integration judge did not pass".into(),
		}),
		Some("merge_conflict") => Some("Parent merge conflict detected".into()),
		Some("unknown_dispatch") => {
			Some("Verification outcome is awaiting reconciliation".into())
		}
		Some("infrastructure") => Some("Verification infrastructure unavailable".into()),
		_ => (record.detail.is_some() && record.status != "passed")
			.then(|| "Verification failed".into()),
	};
	summary.fold_verification = Some(CardFoldVerificationSummary {
		status: record.status,
		attempt_count: record.attempt_count,
		command_passed: record.command_passed,
		integration_verdict: record
			.integration_verdict
			.map(|v| serde_json::from_value(Value::String(v)))
			.transpose()?,
		detail: safe_detail,
	});
	Ok(())
}

async fn goal(
	access: &mut Access,
	root: &Task,
	run: Uuid,
	summary: &mut CardOutcomeSummary,
) -> Result<()> {
	let Some(goal) = root.goal.as_deref() else {
		return Ok(());
	};
	let detail = goals::detail(&mut **access.tx, root).await?;
	let revision = detail.revision();
	let Some(record) = detail.verdicts.iter().rev().find(|v| {
		v.run_id == run
			&& v.goal == goal
			&& v.identity
				.as_ref()
				.is_none_or(|i| i.goal_revision == revision)
	}) else {
		return Ok(());
	};
	if let Some(identity) = &record.identity
		&& crate::apps::execution::repositories::settlement::terminal::attempt_in(
			&mut **access.tx,
			root,
			Some(run),
		)
		.await?
		.id() != Some(identity.attempt_id)
	{
		return Ok(());
	}
	// Prefer the provider references actually billed for this exact judgment.
	// Never let an unrelated auxiliary call mask the adopted verdict's model,
	// and never treat unrecognized model aliases as distinct families.
	let mut worker = root.task_model.as_ref().map(|m| m.model.id.clone());
	let expected_judge = record.model.as_ref().map(|m| m.id.clone());
	let mut judge = expected_judge.clone();
	// orm-query-exception: LIMIT 1 picks the latest main call before judgment.
	let main_usage = native::query(
		&Query::select()
			.columns(["upstream_model", "model_id"])
			.from("inference_usage")
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("purpose").eq("main"))
			.and_where(Expr::col("created_at").lte(Expr::value(record.judged_at)))
			.order_by("created_at", Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **access.tx)
	.await?;
	if let Some(row) = main_usage {
		let model = row.try_get::<String>("model_id")?;
		worker = Some(
			row.try_get::<Option<String>>("upstream_model")?
				.unwrap_or(model),
		);
	}
	if let Some(expected_model) = &expected_judge {
		// orm-query-exception: match the adopted verdict model to avoid unrelated auxiliaries.
		let judge_usage = native::query(
			&Query::select()
				.columns(["upstream_model", "model_id"])
				.from("inference_usage")
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("purpose").eq("auxiliary"))
				.and_where(Expr::col("model_id").eq(Expr::value(expected_model.clone())))
				.and_where(Expr::col("created_at").lte(Expr::value(record.judged_at)))
				.order_by("created_at", Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **access.tx)
		.await?;
		if let Some(row) = judge_usage {
			let model = row.try_get::<String>("model_id")?;
			judge = Some(
				row.try_get::<Option<String>>("upstream_model")?
					.unwrap_or(model),
			);
		}
	}
	summary.goal_verdict = Some(CardGoalVerdict {
		verdict: record.judgment.verdict,
		distinct_judge_family: worker
			.as_deref()
			.zip(judge.as_deref())
			.and_then(|(a, b)| distinct_judge_family(a, b)),
		judge_model: judge,
	});
	summary.goal_reason = Some(record.judgment.reason.clone());
	Ok(())
}

async fn spend(
	access: &mut Access,
	run: Uuid,
	runs: &BTreeMap<Uuid, Uuid>,
	summary: &mut CardOutcomeSummary,
) -> Result<()> {
	let Some(charge) = budgets::charge_of(&mut **access.tx, run).await? else {
		return Ok(());
	};
	let mut nodes = BTreeSet::new();
	let mut duties = BTreeSet::new();
	if !charge.duty.is_nil() {
		duties.insert(charge.duty.to_string());
	}
	let mut ancestors = budgets::ancestors(
		&mut **access.tx,
		&charge.tenant,
		Lineage::Node,
		&charge.node,
	)
	.await?;
	ancestors.push(charge.node.clone());
	for ancestor in ancestors {
		let name = NodeName::parse(&ancestor)?;
		match access.node_resource(&name).await {
			Ok(resource) => {
				if access
					.decide_hint(
						&resource,
						aidash_domain::identity::tenant_administration::NODE_READ,
					)
					.await?
				{
					nodes.insert(ancestor);
				}
			}
			Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => {}
			Err(error) => return Err(error),
		}
	}
	let visible =
		crate::apps::collections::aidash_data::permitted_budgets(access, &nodes, false).await?;
	if visible.is_empty() {
		return Ok(());
	}
	if !charge.duty.is_nil() {
		duties.extend(
			budgets::ancestors(
				&mut **access.tx,
				&charge.tenant,
				Lineage::Duty,
				&charge.duty.to_string(),
			)
			.await?,
		);
	}
	// Tiles have one slot. Prefer the lowest applicable hard limit and
	// fall back to the lowest soft limit only if no hard limit applies.
	let applicable = visible
		.into_iter()
		.map(|b| b.definition)
		.filter(|d| match &d.scope {
			Scope::Tenant => true,
			Scope::Node { node } => nodes.contains(node),
			Scope::Duty { duty_id } => duties.contains(&duty_id.to_string()),
			Scope::Person { subject } => *subject == charge.root_subject,
		})
		.min_by_key(|d| {
			(
				d.hard_limit_nanocredits.is_none(),
				d.hard_limit_nanocredits.or(d.soft_limit_nanocredits),
				d.scope.kind(),
			)
		});
	if let Some(definition) = applicable {
		// Only aggregate spend for runs inside the selected Budget scope, and
		// redact the aggregate if the viewer lacks Budget-read authority for
		// any covered descendant charge.
		let mut covered_runs = Vec::new();
		let mut incomplete = false;
		let mut node_allowed = BTreeMap::<String, bool>::new();
		let mut node_budgets = BTreeMap::<String, bool>::new();
		for &run_id in runs.keys() {
			let Some(run_charge) = budgets::charge_of(&mut **access.tx, run_id).await? else {
				continue;
			};
			let in_scope = match &definition.scope {
				Scope::Tenant => run_charge.tenant == charge.tenant,
				Scope::Node { node } => {
					if run_charge.node == *node {
						true
					} else {
						budgets::ancestors(
							&mut **access.tx,
							&run_charge.tenant,
							Lineage::Node,
							&run_charge.node,
						)
						.await?
						.iter()
						.any(|ancestor| ancestor == node)
					}
				}
				Scope::Duty { duty_id } => {
					if run_charge.duty.to_string() == duty_id.to_string() {
						true
					} else if run_charge.duty.is_nil() {
						false
					} else {
						budgets::ancestors(
							&mut **access.tx,
							&run_charge.tenant,
							Lineage::Duty,
							&run_charge.duty.to_string(),
						)
						.await?
						.iter()
						.any(|ancestor| ancestor == &duty_id.to_string())
					}
				}
				Scope::Person { subject } => run_charge.root_subject == *subject,
			};
			if !in_scope {
				continue;
			}
			let can_read_node = match node_allowed.get(&run_charge.node) {
				Some(&allowed) => allowed,
				None => {
					let allowed = if nodes.contains(&run_charge.node) {
						true
					} else {
						let name = NodeName::parse(&run_charge.node)?;
						match access.node_resource(&name).await {
							Ok(resource) => {
								access
									.decide_hint(
										&resource,
										aidash_domain::identity::tenant_administration::NODE_READ,
									)
									.await?
							}
							Err(Error::NotFound(_) | Error::ForbiddenBecause(_)) => false,
							Err(error) => return Err(error),
						}
					};
					node_allowed.insert(run_charge.node.clone(), allowed);
					allowed
				}
			};
			let has_budget_read = if !can_read_node {
				false
			} else {
				match node_budgets.get(&run_charge.node) {
					Some(&allowed) => allowed,
					None => {
						let single = BTreeSet::from([run_charge.node.clone()]);
						let allowed = !crate::apps::collections::aidash_data::permitted_budgets(
							access, &single, false,
						)
						.await?
						.is_empty();
						node_budgets.insert(run_charge.node.clone(), allowed);
						allowed
					}
				}
			};
			if !has_budget_read {
				incomplete = true;
				break;
			}
			covered_runs.push(run_id);
		}
		summary.flow_spend_nanocredits = if incomplete || covered_runs.is_empty() {
			None
		} else {
			topology::cost_at(access, covered_runs, None).await?
		};
		summary.budget_limit_nanocredits = definition
			.hard_limit_nanocredits
			.or(definition.soft_limit_nanocredits);
		summary.budget_scope = Some(definition.scope.kind().into());
	}
	Ok(())
}

pub(crate) fn add_delta(
	delta: &mut CardFileDeltaSummary,
	path: &str,
	drive: Option<&str>,
	before: bool,
	after: bool,
) {
	let kind = match (before, after) {
		(false, true) => {
			delta.added += 1;
			FileDeltaKind::Added
		}
		(true, false) => {
			delta.deleted += 1;
			FileDeltaKind::Deleted
		}
		(true, true) => {
			delta.modified += 1;
			FileDeltaKind::Modified
		}
		(false, false) => return,
	};
	if delta.top_paths.len() < 10 {
		delta.top_paths.push(CardFileDelta {
			path: path.to_owned(),
			kind,
			drive: drive.map(str::to_owned),
			summary: None,
		});
	}
}

async fn drives(
	access: &mut Access,
	runs: &BTreeMap<Uuid, Uuid>,
	summary: &mut CardOutcomeSummary,
) -> Result<()> {
	let versions = native::query(
		&Query::select()
			.columns([("drives", "node"), ("v", "drive_id"), ("v", "version")])
			.expr_as(Expr::col(("prior", "id")), Alias::new("prior_id"))
			.from_as("drive_versions", Alias::new("v"))
			.inner_join(
				"drives",
				Expr::col(("drives", "id")).equals(("v", "drive_id")),
			)
			.left_join(
				reinhardt::query::TableRef::table_alias("drive_versions", "prior"),
				Expr::col(("prior", "drive_id"))
					.equals(("v", "drive_id"))
					.and(
						Expr::col(("prior", "version"))
							.eq(Expr::col(("v", "version")).sub(Expr::value(1_i64))),
					),
			)
			.and_where(Expr::col(("v", "run_id")).is_in(runs.keys().copied().map(Expr::value)))
			.order_by(("drives", "node"), Order::Asc)
			.order_by(("v", "version"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **access.tx)
	.await?;
	for version in versions {
		let name: String = version.try_get("node")?;
		let drive_id: Uuid = version.try_get("drive_id")?;
		let number: i64 = version.try_get("version")?;
		let (drive, grant) =
			match crate::apps::drives::repository::drive(access, &NodeName::parse(&name)?, false)
				.await
			{
				Ok((drive, grant)) if drive.id == drive_id => (drive, grant),
				Ok(_) | Err(Error::ForbiddenBecause(_) | Error::NotFound(_)) => continue,
				Err(e) => return Err(e),
			};
		// orm-query-exception: a replacement has both a removal and insertion in this version.
		let entries = native::query(
			&Query::select()
				.columns(["path", "added_in_version", "removed_in_version"])
				.from("drive_entries")
				.and_where(Expr::col("drive_id").eq(Expr::value(drive_id)))
				.and_where(
					Expr::col("added_in_version")
						.eq(number)
						.or(Expr::col("removed_in_version").eq(number)),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut **access.tx)
		.await?;
		let mut changes = BTreeMap::<String, (bool, bool)>::new();
		for entry in entries {
			let path: String = entry.try_get("path")?;
			if !grant.authority().reads(drive.closed, &path) {
				continue;
			}
			let (before, after) = changes.entry(path).or_default();
			*before |= entry.try_get::<Option<i64>>("removed_in_version")? == Some(number);
			*after |= entry.try_get::<i64>("added_in_version")? == number;
		}
		if changes.is_empty() {
			continue;
		}
		for (path, (before, after)) in changes {
			add_delta(&mut summary.file_deltas, &path, Some(&name), before, after);
		}
		if !summary
			.prior_drive_versions
			.iter()
			.any(|r| r.drive_id == drive_id)
		{
			summary.prior_drive_versions.push(PriorDriveVersionRef {
				drive_id,
				drive_name: name,
				version_id: version.try_get("prior_id")?,
				version_number: Some(number - 1),
			});
		}
	}
	Ok(())
}
