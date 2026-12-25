//! Short-lived provider request capture for the last accepted inference.
use crate::{
	Error, Result,
	apps::execution::models::context_journal::RunContextJournal,
	database::{lock_order::LockMode, native},
	store::RunStore,
};
use aidash_domain::{
	Run,
	memory::closing::WireRequest,
	model::ModelConfig,
	provider::progress::InferenceAttemptId,
	provider::{InputFormat, ModelContext, ModelRequest, ToolSpec},
};
use chrono::{Duration, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use uuid::Uuid;

const TABLE: &str = "memory_closing_prefixes";

async fn opted_in(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<bool> {
	let mut query = Query::select();
	query
		.column(("task_executions", "id"))
		.from(Alias::new("task_executions"))
		.inner_join(
			Alias::new("authorization_execution"),
			Expr::col(("authorization_execution", "run_id")).equals(("task_executions", "id")),
		)
		.inner_join(
			Alias::new("memory_learning_enrollments"),
			Condition::all()
				.add(
					Expr::col(("memory_learning_enrollments", "tenant"))
						.equals(("task_executions", "tenant")),
				)
				.add(
					Expr::col(("memory_learning_enrollments", "node"))
						.equals(("task_executions", "node")),
				)
				.add(
					Expr::col(("memory_learning_enrollments", "requester"))
						.equals(("authorization_execution", "root_subject")),
				),
		)
		.inner_join(
			Alias::new("duties"),
			Expr::col(("duties", "id")).equals(("memory_learning_enrollments", "duty_id")),
		)
		.and_where(Expr::col(("task_executions", "id")).eq(Expr::value(run)))
		.and_where(Expr::col(("memory_learning_enrollments", "selection")).is_not_null())
		.and_where(Expr::col(("memory_learning_enrollments", "payer")).is_not_null())
		.and_where(Expr::col(("duties", "halt")).is_null())
		.limit(1);
	Ok(crate::database::lock_order::query_optional(
		tx,
		crate::database::lock_order::LockResource::MemoryLearningEnrollments,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Share,
		None,
		query,
		Some(&["memory_learning_enrollments"]),
	)
	.await?
	.is_some())
}

pub(crate) async fn enabled(store: &RunStore, run: Uuid) -> Result<bool> {
	let pool = store.store.pool.clone();
	let scope = store.scope.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			pool.scoped_with(outside, &scope, async |tx| opted_in(&mut **tx, run).await)
				.await
		})
	})
	.await
	.map_err(|error| Error::Conflict(error.to_string()))?;
	output.apply_refusal_note();
	output.value
}

pub(crate) async fn retain(
	store: &RunStore,
	run: Uuid,
	attempt: InferenceAttemptId,
	request: WireRequest,
) -> Result<()> {
	let pool = store.store.pool.clone();
	let scope = store.scope.clone();
	let output = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
		Box::pin(async move {
			pool.scoped_with(outside, &scope, async |tx| {
				if !opted_in(&mut **tx, run).await? {
					return Ok(());
				}
				// An erased Run keeps no copy of its requests. The lock lets a
				// concurrent erasure see this one.
				if let Err(error) =
					RunContextJournal::require_events(&mut **tx, run, LockMode::Share).await
				{
					return match error {
						Error::JournalExpired => Ok(()),
						error => Err(error),
					};
				}
				let Some(latest) = native::query(
					&Query::select()
						.columns(["id", "tenant", "first_seq"].map(Alias::new))
						.from(Alias::new("inference_attempts"))
						.and_where(Expr::col("run_id").eq(Expr::value(run)))
						.and_where(Expr::col("outcome").eq("accepted"))
						.order_by(Alias::new("first_seq"), Order::Desc)
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.fetch_optional(&mut **tx)
				.await?
				else {
					return Ok(());
				};
				if latest.try_get::<Uuid>("id")? != attempt.0 {
					return Ok(());
				}
				let sequence: i64 = latest.try_get("first_seq")?;
				let tenant: String = latest.try_get("tenant")?;
				let request = serde_json::to_value(request)?;
				let expires = Utc::now() + Duration::minutes(15);
				native::query(
					&Query::insert()
						.into_table(Alias::new(TABLE))
						.columns(
							[
								"run_id",
								"tenant",
								"attempt_id",
								"attempt_sequence",
								"request",
								"expires_at",
							]
							.map(Alias::new),
						)
						.values_panic::<_, reinhardt::query::Value>([
							run.into(),
							tenant.into(),
							attempt.0.into(),
							sequence.into(),
							request.clone().into(),
							expires.into(),
						])
						.on_conflict(
							OnConflict::column(Alias::new("run_id"))
								.do_nothing()
								.to_owned(),
						)
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
				native::query(
					&Query::update()
						.table(Alias::new(TABLE))
						.value(Alias::new("attempt_id"), attempt.0)
						.value(Alias::new("attempt_sequence"), sequence)
						.value(Alias::new("request"), request)
						.value(Alias::new("expires_at"), expires)
						.and_where(Expr::col("run_id").eq(Expr::value(run)))
						.and_where(Expr::col("attempt_sequence").lt(sequence))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
				Ok(())
			})
			.await
		})
	})
	.await
	.map_err(|error| Error::Conflict(error.to_string()))?;
	output.apply_refusal_note();
	output.value
}

pub(crate) async fn load(
	lease: &mut super::access::Lease<'_>,
	run: Uuid,
) -> Result<Option<WireRequest>> {
	let latest = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("inference_attempts"))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("outcome").eq("accepted"))
		.order_by(Alias::new("first_seq"), Order::Desc)
		.limit(1)
		.to_owned();
	native::query_scalar(
		&Query::select()
			.column(Alias::new("request"))
			.from(Alias::new(TABLE))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("attempt_id").in_subquery(latest))
			.and_where(Expr::col("expires_at").gt(Expr::value(Utc::now())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await
}

/// Rebuild the equivalent final request from the Run's retained Journal when
/// the exact wire record is gone (#1205 decision 3). The system prompt comes
/// from the pinned Harness Contract and Standing Instructions, the tool
/// definitions from the admitted Binding snapshot, and the messages from the
/// Context Journal. No salt or prompt-cache session is added, so the caller
/// sends it without a cache hit.
pub(crate) fn rebuild_request(run: &Run, config: &ModelConfig) -> Result<Option<ModelRequest>> {
	rebuild_from_context(&run.context, config)
}

fn rebuild_from_context(
	context: &aidash_domain::context::Context,
	config: &ModelConfig,
) -> Result<Option<ModelRequest>> {
	let Some(snapshot) = &context.binding_snapshot else {
		return Ok(None);
	};
	let Some(agent) = snapshot
		.definitions
		.iter()
		.find(|definition| definition.identity == snapshot.agent)
	else {
		return Ok(None);
	};
	let Ok(bindings) = serde_json::from_value::<aidash_domain::registry::bindings::AgentBindings>(
		agent.definition.config.clone(),
	) else {
		return Ok(None);
	};
	// A retired pin cannot render the original header; leave the ordinary
	// request to run instead of guessing.
	let Ok(contract) = aidash_domain::registry::execution_contract(
		bindings.projection_version,
		bindings.harness_contract,
	) else {
		return Ok(None);
	};
	let standing = context.standing_instructions.clone().unwrap_or_default();
	let instructions = aidash_domain::harness_contract::system_text(
		contract,
		&standing,
		&bindings.instructions,
		&[],
		"",
	);
	let mut tools = Vec::new();
	for binding in &snapshot.bindings {
		if binding.excluded_reason.is_some() || binding.definition.kind != "tool" {
			continue;
		}
		let Some(alias) = &binding.alias else {
			continue;
		};
		tools.push(ToolSpec {
			name: alias.clone(),
			description: binding
				.definition
				.description
				.get("en")
				.cloned()
				.unwrap_or_default(),
			parameters: binding.definition.schema.clone(),
		});
	}
	let request = ModelRequest {
		instructions,
		context: ModelContext::Native(aidash_domain::projection::native::native_context(
			context,
			&serde_json::Value::Null,
		)),
		tools,
		max_output_tokens: None,
		response_format: Some(aidash_domain::memory::closing::Answer::response_format()),
		input_format: InputFormat::for_model(config),
		..Default::default()
	};
	Ok(Some(request))
}

pub(crate) async fn discard(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<()> {
	native::query(
		&Query::delete()
			.from_table(Alias::new(TABLE))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

pub(crate) async fn discard_enrollment(
	access: &mut crate::authorization::access::Access,
	node: &aidash_domain::nodes::NodeName,
) -> Result<()> {
	let runs = Query::select()
		.column(("task_executions", "id"))
		.from(Alias::new("task_executions"))
		.inner_join(
			Alias::new("authorization_execution"),
			Expr::col(("authorization_execution", "run_id")).equals(("task_executions", "id")),
		)
		.and_where(Expr::col(("task_executions", "node")).eq(node.as_str()))
		.and_where(Expr::col(("task_executions", "tenant")).eq(access.identity.tenant.as_str()))
		.and_where(
			Expr::col(("authorization_execution", "root_subject"))
				.eq(access.identity.subject.as_str()),
		)
		.to_owned();
	native::query(
		&Query::delete()
			.from_table(Alias::new(TABLE))
			.and_where(Expr::col("run_id").in_subquery(runs))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *access.tx)
	.await?;
	Ok(())
}

pub(crate) async fn prune(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
) -> Result<()> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	let scope = TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
	let expired = Query::select()
		.column(Alias::new("run_id"))
		.from(Alias::new(TABLE))
		.and_where(Expr::col("expires_at").lte(Expr::value(Utc::now())))
		.order_by(Alias::new("expires_at"), Order::Asc)
		.limit(128)
		.to_owned();
	native::query(
		&Query::delete()
			.from_table(Alias::new(TABLE))
			.and_where(Expr::col("run_id").in_subquery(expired))
			.and_where(Expr::col("expires_at").lte(Expr::value(Utc::now())))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.in_scope_with(outside, &scope))
	.await?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::{
		context::{Context, ContextEvent, HistoryEntry},
		provider::ToolCall,
		registry::{
			Entry,
			bindings::{
				BindingOrigin, BindingSnapshot, Narrowing, QualifiedRef, ResolvedBinding,
				ResolvedDefinition,
			},
		},
		standing_instructions::StandingInstructions,
	};
	use serde_json::json;

	fn entry(id: &str, kind: &str, config: serde_json::Value) -> Entry {
		serde_json::from_value(json!({
			"id": id,
			"version": "1.0.0",
			"kind": kind,
			"name": {"en": id},
			"description": {"en": "Fixture"},
			"schema": {"type": "object"},
			"config": config
		}))
		.unwrap()
	}

	fn reference(id: &str) -> QualifiedRef {
		QualifiedRef {
			registry_deployment: "aidash://local".into(),
			id: id.into(),
			version: "1.0.0".into(),
		}
	}

	fn snapshot() -> BindingSnapshot {
		let agent = reference("agent");
		BindingSnapshot {
			task_model: None,
			schema_version: 1,
			agent: agent.clone(),
			remote: false,
			bindings: vec![ResolvedBinding {
				identity: reference("file_read"),
				definition: entry("file_read", "tool", json!({})),
				digest: "tool-digest".into(),
				origin: BindingOrigin::Explicit,
				alias: Some("file_read".into()),
				narrow: Narrowing::default(),
				installation: None,
				provider_contract_digest: None,
				provider_implementation: None,
				excluded_reason: None,
			}],
			definitions: vec![ResolvedDefinition {
				identity: agent,
				definition: entry(
					"agent",
					"agent",
					json!({
						"model": {"id": "fixture", "version": "1.0.0"},
						"instructions": "Do the task.",
						"bindings": [],
						"remove_default": []
					}),
				),
				digest: "agent-digest".into(),
			}],
			agent_plugins: vec![],
		}
	}

	/// #1205 decision 3: the Journal rebuild restores the system prompt, the
	/// tool definitions and the messages the retained prefix would have held.
	#[test]
	fn rebuild_restores_the_request_from_the_retained_journal() {
		let context = Context {
			binding_snapshot: Some(Box::new(snapshot())),
			standing_instructions: Some(StandingInstructions {
				tenant: "Tenant rule".into(),
				..Default::default()
			}),
			history: vec![
				HistoryEntry::new(
					1,
					ContextEvent::tool(
						ToolCall {
							id: "read-1".into(),
							name: "file_read".into(),
							arguments: json!({}),
						},
						json!({"text": "the retained fact"}),
					),
				),
				HistoryEntry::new(
					2,
					ContextEvent::Assistant {
						provider_activity: vec![],
						epoch: 1,
						text: "the final answer".into(),
						calls: vec![],
						reasoning: None,
					},
				),
			],
			..Default::default()
		};
		let config: ModelConfig = serde_json::from_value(json!({
			"provider": "openrouter",
			"model_id": "fixture",
			"endpoint": "https://openrouter.ai/api/v1",
			"context_window": 62000,
			"provider_max_output_tokens": 1024,
			"modalities": ["text"],
			"cost": {}
		}))
		.unwrap();
		let request = rebuild_from_context(&context, &config)
			.unwrap()
			.expect("a retained snapshot rebuilds the request");
		assert!(request.instructions.contains("# Tenant instructions"));
		assert!(request.instructions.contains("Tenant rule"));
		assert!(request.instructions.contains("Do the task."));
		assert_eq!(request.tools.len(), 1);
		assert_eq!(request.tools[0].name, "file_read");
		assert!(request.max_output_tokens.is_none());
		assert!(request.response_format.is_some());
		let body = request.input_body();
		let messages = body["messages"].as_array().unwrap();
		assert!(messages.iter().any(|message| {
			message["content"]
				.as_str()
				.is_some_and(|content| content.contains("the retained fact"))
		}));
		assert!(messages.iter().any(|message| {
			message["content"]
				.as_str()
				.is_some_and(|content| content.contains("the final answer"))
		}));
	}
}
