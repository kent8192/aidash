//! Agent tool execution for versioned collections (#1655).
//!
//! Resolves the calling Run's execution grant and chain-root person (matching
//! `duty_events::caller_access`), delegates authorization and persistence to
//! `collections::service`, and surfaces structured domain errors back to the
//! model.
use super::repository::{
	AggregateParams, BatchOp, CollectionRef, CollectionRuleSpec, CollectionsError,
	CollectionsErrorCode, RecordQueryParams,
};
use super::service::{self, CallContext};
use crate::authorization::identity::SubjectIdentity;
use crate::federation::Federation;
use aidash_application::collections::{
	CollectionCreateInput, CollectionRuleSetInput, RecordQueryInput, RecordWriteInput,
	RecordWriteOp, RuleKindInput, RuleSetAction,
};
use aidash_application::ports::authorization::ExecutionGrantRepository;
use serde_json::{Value, json};
use uuid::Uuid;

fn map_tool_error(err: CollectionsError) -> aidash_application::Error {
	match err {
		CollectionsError::Domain {
			code: CollectionsErrorCode::Forbidden,
			message,
			..
		} => {
			tracing::debug!(%message, "collection tool refused");
			aidash_application::Error::Forbidden
		}
		CollectionsError::Domain {
			code,
			message,
			details,
		} => {
			let payload = match details {
				Some(details) => json!({
					"code": code.as_str(),
					"message": message,
					"details": details,
				}),
				None => json!({
					"code": code.as_str(),
					"message": message,
				}),
			};
			aidash_application::Error::Invalid(payload.to_string())
		}
		CollectionsError::Server(server_err) => server_err.into(),
	}
}

async fn resolve_caller_identity(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &aidash_domain::Run,
) -> aidash_application::Result<SubjectIdentity> {
	if !run.is_local(f.config.deployment.as_str()) {
		return Err(aidash_application::Error::Invalid(
			"a Run that arrived through Federation cannot access collections".into(),
		));
	}
	let grant = crate::apps::identity::repositories::execution::Grants { store: &f.store }
		.grant(outside, run.id)
		.await?
		.ok_or(aidash_application::Error::Forbidden)?;
	let person = crate::apps::identity::repositories::oauth_connections::owner_of_run(
		outside, &f.store, run,
	)
	.await?
	.map(|owner| owner.subject)
	.ok_or_else(|| {
		aidash_application::Error::Invalid(
			"this Run's delegation chain does not start at a person".into(),
		)
	})?;
	Ok(SubjectIdentity {
		http_session: None,
		credential_id: grant.credential_id,
		tenant: grant.tenant,
		subject: person,
	})
}

async fn resolve_collection_id<'a>(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	caller: impl Into<service::RecordsCaller<'a>>,
	node: &str,
	collection: &str,
) -> aidash_application::Result<Uuid> {
	service::get_collection(
		outside,
		f,
		caller,
		node,
		&CollectionRef::Name(collection.to_owned()),
	)
	.await
	.map(|col| col.id)
	.map_err(map_tool_error)
}

async fn resolve_collection_id_for_write(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection: &str,
) -> aidash_application::Result<Uuid> {
	service::get_collection_for_write(
		outside,
		f,
		identity,
		node,
		&CollectionRef::Name(collection.to_owned()),
	)
	.await
	.map(|col| col.id)
	.map_err(map_tool_error)
}

async fn resolve_collection_id_for_admin(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	node: &str,
	collection: &str,
) -> aidash_application::Result<Uuid> {
	service::get_collection_for_admin(
		outside,
		f,
		identity,
		node,
		&CollectionRef::Name(collection.to_owned()),
	)
	.await
	.map(|col| col.id)
	.map_err(map_tool_error)
}

fn convert_batch_ops(operations: Vec<RecordWriteOp>) -> Vec<BatchOp> {
	operations
		.into_iter()
		.map(|op| match op {
			RecordWriteOp::Insert { id, data, evidence } => BatchOp::Insert { id, data, evidence },
			RecordWriteOp::Update {
				id,
				expected_version,
				patch,
				evidence,
			} => BatchOp::Update {
				id,
				expected_version,
				patch,
				evidence,
			},
			RecordWriteOp::Delete {
				id,
				expected_version,
				evidence,
			} => BatchOp::Delete {
				id,
				expected_version,
				evidence,
			},
			RecordWriteOp::Restore { id, evidence } => BatchOp::Restore { id, evidence },
		})
		.collect()
}

pub(crate) async fn execute(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &aidash_domain::Run,
	_call_key: &str,
	name: &str,
	input: Value,
) -> aidash_application::Result<Value> {
	let identity = resolve_caller_identity(outside, f, run).await?;
	let call_ctx = CallContext {
		run_id: Some(run.id),
		run_task_id: Some(run.task_id),
		app_version_id: None,
		script_tool_version: None,
		cause_event_id: None,
	};
	match name {
		"collection_create" => {
			let parsed: CollectionCreateInput = serde_json::from_value(input)?;
			let created = service::create_collection(
				outside,
				f,
				&identity,
				&parsed.node,
				&parsed.name,
				parsed.retention_days,
			)
			.await
			.map_err(map_tool_error)?;
			Ok(serde_json::to_value(created)?)
		}
		"collection_rule_set" => {
			let parsed: CollectionRuleSetInput = serde_json::from_value(input)?;
			let col_id = match parsed.action {
				RuleSetAction::ListViolations => {
					let read_caller = service::RecordsCaller::app(&identity, &call_ctx, true);
					resolve_collection_id(outside, f, read_caller, &parsed.node, &parsed.collection)
						.await?
				}
				RuleSetAction::Add | RuleSetAction::Remove => {
					resolve_collection_id_for_admin(
						outside,
						f,
						&identity,
						&parsed.node,
						&parsed.collection,
					)
					.await?
				}
			};
			match parsed.action {
				RuleSetAction::Add => {
					let field_path = parsed.field_path.ok_or_else(|| {
						aidash_application::Error::Invalid(
							"collection_rule_set action 'add' requires field_path".into(),
						)
					})?;
					let rule_kind = parsed.rule_kind.ok_or_else(|| {
						aidash_application::Error::Invalid(
							"collection_rule_set action 'add' requires rule_kind".into(),
						)
					})?;
					let spec = match rule_kind {
						RuleKindInput::Unique => {
							if parsed.value_type.is_some() || parsed.target_collection.is_some() {
								return Err(aidash_application::Error::Invalid(
									"unique rule does not accept value_type or target_collection"
										.into(),
								));
							}
							CollectionRuleSpec::Unique
						}
						RuleKindInput::Required => {
							if parsed.value_type.is_some() || parsed.target_collection.is_some() {
								return Err(aidash_application::Error::Invalid(
									"required rule does not accept value_type or target_collection"
										.into(),
								));
							}
							CollectionRuleSpec::Required
						}
						RuleKindInput::Type => {
							if parsed.target_collection.is_some() {
								return Err(aidash_application::Error::Invalid(
									"type rule does not accept target_collection".into(),
								));
							}
							let value_type = parsed.value_type.ok_or_else(|| {
								aidash_application::Error::Invalid(
									"type rule requires value_type".into(),
								)
							})?;
							CollectionRuleSpec::Type(value_type)
						}
						RuleKindInput::Reference => {
							if parsed.value_type.is_some() {
								return Err(aidash_application::Error::Invalid(
									"reference rule does not accept value_type".into(),
								));
							}
							let target = parsed.target_collection.ok_or_else(|| {
								aidash_application::Error::Invalid(
									"reference rule requires target_collection".into(),
								)
							})?;
							CollectionRuleSpec::Reference {
								target_collection: CollectionRef::Name(target),
							}
						}
					};
					let rule = service::set_rule(
						outside,
						f,
						&identity,
						&parsed.node,
						col_id,
						&field_path,
						&spec,
					)
					.await
					.map_err(map_tool_error)?;
					Ok(serde_json::to_value(rule)?)
				}
				RuleSetAction::Remove => {
					let rule_id = parsed.rule_id.ok_or_else(|| {
						aidash_application::Error::Invalid(
							"collection_rule_set action 'remove' requires rule_id".into(),
						)
					})?;
					service::remove_rule(outside, f, &identity, &parsed.node, col_id, rule_id)
						.await
						.map_err(map_tool_error)?;
					Ok(json!({ "removed": true, "rule_id": rule_id }))
				}
				RuleSetAction::ListViolations => {
					let read_caller = service::RecordsCaller::app(&identity, &call_ctx, true);
					let violations = service::list_rule_violations(
						outside,
						f,
						read_caller,
						&parsed.node,
						col_id,
						parsed.field_path.as_deref(),
					)
					.await
					.map_err(map_tool_error)?;
					Ok(json!({ "violations": violations }))
				}
			}
		}
		"record_query" => {
			let parsed: RecordQueryInput = serde_json::from_value(input)?;
			let read_caller = service::RecordsCaller::app(&identity, &call_ctx, true);
			let col_id =
				resolve_collection_id(outside, f, read_caller, &parsed.node, &parsed.collection)
					.await?;
			if let Some(target_record_id) = parsed.versions_of {
				if parsed.record_id.is_some()
					|| parsed.group_by.is_some()
					|| parsed.aggregates.is_some()
					|| parsed.filter.is_some()
					|| parsed.sort.is_some()
					|| parsed.include_references.is_some()
				{
					return Err(aidash_application::Error::Invalid(
						"versions_of cannot be combined with record_id, filter, sort, group_by, aggregates, or include_references".into(),
					));
				}
				let versions = service::list_record_versions(
					outside,
					f,
					read_caller,
					&parsed.node,
					col_id,
					target_record_id,
					parsed.limit,
					parsed.offset,
				)
				.await
				.map_err(map_tool_error)?;
				return Ok(json!({ "versions": versions }));
			}
			if let Some(record_id) = parsed.record_id {
				if parsed.group_by.is_some()
					|| parsed.aggregates.is_some()
					|| parsed.filter.is_some()
					|| parsed.sort.is_some()
					|| parsed.include_references.is_some()
				{
					return Err(aidash_application::Error::Invalid(
						"record_id cannot be combined with filter, sort, group_by, aggregates, or include_references".into(),
					));
				}
				let record = service::get_record(
					outside,
					f,
					read_caller,
					&parsed.node,
					col_id,
					record_id,
					parsed.include_deleted.unwrap_or(false),
				)
				.await
				.map_err(map_tool_error)?;
				return Ok(serde_json::to_value(record)?);
			}
			if parsed.aggregates.is_some() || parsed.group_by.is_some() {
				if parsed.sort.is_some() || parsed.include_references.is_some() {
					return Err(aidash_application::Error::Invalid(
						"aggregate queries cannot be combined with sort or include_references"
							.into(),
					));
				}
				let params = AggregateParams {
					filter: parsed.filter,
					group_by: parsed.group_by.unwrap_or_default(),
					aggregates: parsed.aggregates.unwrap_or_default(),
					include_deleted: parsed.include_deleted.unwrap_or(false),
				};
				let rows = service::aggregate_records(
					outside,
					f,
					read_caller,
					&parsed.node,
					col_id,
					&params,
				)
				.await
				.map_err(map_tool_error)?;
				return Ok(json!({ "rows": rows }));
			}
			let params = RecordQueryParams {
				filter: parsed.filter,
				sort: parsed.sort.unwrap_or_default(),
				limit: parsed.limit,
				offset: parsed.offset,
				include_deleted: parsed.include_deleted.unwrap_or(false),
				include_references: parsed.include_references.unwrap_or_default(),
			};
			let page =
				service::query_records(outside, f, read_caller, &parsed.node, col_id, &params)
					.await
					.map_err(map_tool_error)?;
			Ok(serde_json::to_value(page)?)
		}
		"record_write" => {
			let parsed: RecordWriteInput = serde_json::from_value(input)?;
			match parsed {
				RecordWriteInput::Insert {
					node,
					collection,
					id,
					data,
					evidence,
				} => {
					let col_id =
						resolve_collection_id_for_write(outside, f, &identity, &node, &collection)
							.await?;
					let record = service::insert_record(
						outside, f, &identity, &node, col_id, id, &data, evidence, &call_ctx,
					)
					.await
					.map_err(map_tool_error)?;
					Ok(serde_json::to_value(record)?)
				}
				RecordWriteInput::Update {
					node,
					collection,
					id,
					expected_version,
					patch,
					evidence,
				} => {
					let col_id =
						resolve_collection_id_for_write(outside, f, &identity, &node, &collection)
							.await?;
					let record = service::update_record(
						outside,
						f,
						&identity,
						&node,
						col_id,
						id,
						expected_version,
						&patch,
						evidence,
						&call_ctx,
					)
					.await
					.map_err(map_tool_error)?;
					Ok(serde_json::to_value(record)?)
				}
				RecordWriteInput::Delete {
					node,
					collection,
					id,
					expected_version,
					evidence,
				} => {
					let col_id =
						resolve_collection_id_for_write(outside, f, &identity, &node, &collection)
							.await?;
					let record = service::delete_record(
						outside,
						f,
						&identity,
						&node,
						col_id,
						id,
						expected_version,
						evidence,
						&call_ctx,
					)
					.await
					.map_err(map_tool_error)?;
					Ok(serde_json::to_value(record)?)
				}
				RecordWriteInput::Restore {
					node,
					collection,
					id,
					evidence,
				} => {
					let col_id =
						resolve_collection_id_for_admin(outside, f, &identity, &node, &collection)
							.await?;
					let record = service::restore_record(
						outside, f, &identity, &node, col_id, id, evidence, &call_ctx,
					)
					.await
					.map_err(map_tool_error)?;
					Ok(serde_json::to_value(record)?)
				}
				RecordWriteInput::Batch {
					node,
					collection,
					operations,
					evidence,
				} => {
					let col_id =
						resolve_collection_id_for_write(outside, f, &identity, &node, &collection)
							.await?;
					let ops = convert_batch_ops(operations);
					let outcomes = service::batch_write(
						outside, f, &identity, &node, col_id, &ops, evidence, &call_ctx,
					)
					.await
					.map_err(map_tool_error)?;
					Ok(json!({ "outcomes": outcomes }))
				}
			}
		}
		other => Err(aidash_application::Error::Invalid(format!(
			"unknown collection tool '{other}'"
		))),
	}
}
