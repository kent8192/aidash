//! Agent tool execution for versioned collections (#1655).
//!
//! Resolves the calling Run's execution grant and chain-root person (matching
//! `duty_events::caller_access`), delegates authorization and persistence to
//! `collections::service`, and answers a refusal with a receipt that names it.
use super::repository::{
	AggregateParams, CollectionRef, CollectionRuleSpec, CollectionsError, CollectionsErrorCode,
	RecordQueryParams,
};
use super::service::{self, CallContext};
use crate::authorization::identity::SubjectIdentity;
use crate::federation::Federation;
use aidash_application::collections::{
	CollectionCreateInput, CollectionRuleSetInput, RecordQueryInput, RecordWriteInput,
	RuleKindInput, RuleSetAction,
};
use aidash_application::ports::authorization::ExecutionGrantRepository;
use aidash_domain::collections::refusal::{CollectionArguments, CollectionRefusal};
use aidash_domain::drive::refusal::DataRefusal;
use serde_json::{Value, json};
use uuid::Uuid;

/// Why a collection tool call ends without its result.
enum Stop {
	/// The call is answered with a receipt that names the refusal.
	Refused(CollectionRefusal),
	/// An authority refusal or a failure, which is not this tool's to answer.
	Error(aidash_application::Error),
}

impl From<aidash_application::Error> for Stop {
	fn from(error: aidash_application::Error) -> Self {
		Self::Error(error)
	}
}

impl From<serde_json::Error> for Stop {
	fn from(error: serde_json::Error) -> Self {
		Self::Error(error.into())
	}
}

impl From<CollectionArguments> for Stop {
	fn from(arguments: CollectionArguments) -> Self {
		Self::Refused(CollectionRefusal::Arguments(arguments))
	}
}

fn map_tool_error(err: CollectionsError) -> Stop {
	match err {
		CollectionsError::Domain {
			code,
			message,
			details,
		} => {
			let text = details.as_ref().map(Value::to_string);
			Stop::Refused(match code {
				CollectionsErrorCode::Forbidden => {
					tracing::debug!(%message, "collection tool refused");
					return Stop::Error(aidash_application::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					));
				}
				CollectionsErrorCode::NotFound => CollectionRefusal::NotFound,
				CollectionsErrorCode::VersionConflict => version_conflict(message, details),
				CollectionsErrorCode::DuplicateKey => CollectionRefusal::DuplicateKey {
					message,
					details: text,
				},
				CollectionsErrorCode::BrokenReference => CollectionRefusal::BrokenReference {
					message,
					details: text,
				},
				CollectionsErrorCode::RuleViolation => CollectionRefusal::RuleViolation {
					message,
					details: text,
				},
				CollectionsErrorCode::QuotaExceeded => CollectionRefusal::QuotaExceeded { message },
				CollectionsErrorCode::Invalid => CollectionRefusal::Invalid {
					message,
					details: text,
				},
			})
		}
		CollectionsError::Server(error) => match error {
			crate::Error::Invalid(message) | crate::Error::Unprocessable(message) => {
				Stop::Refused(CollectionRefusal::Invalid {
					message,
					details: None,
				})
			}
			crate::Error::NotFound(_) => Stop::Refused(CollectionRefusal::NotFound),
			crate::Error::Conflict(message) => {
				Stop::Refused(CollectionRefusal::Conflict { message })
			}
			error => Stop::Error(error.into()),
		},
	}
}

/// The record and versions of a conflict, which its details carry.
fn version_conflict(message: String, details: Option<Value>) -> CollectionRefusal {
	let read = || {
		let details = details.as_ref()?;
		Some(CollectionRefusal::VersionConflict {
			record: Uuid::parse_str(details["record_id"].as_str()?).ok()?,
			expected: details["expected_version"].as_i64()?,
			actual: details["actual_version"].as_i64()?,
		})
	};
	read().unwrap_or(CollectionRefusal::Conflict { message })
}

async fn resolve_caller_identity(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &aidash_domain::Run,
) -> Result<SubjectIdentity, Stop> {
	if !run.is_local(f.config.deployment.as_str()) {
		return Err(Stop::Refused(CollectionRefusal::RemoteRun));
	}
	let grant = crate::apps::identity::repositories::execution::Grants { store: &f.store }
		.grant(outside, run.id)
		.await?
		.ok_or(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))?;
	let person = crate::apps::identity::repositories::oauth_connections::owner_of_run(
		outside, &f.store, run,
	)
	.await?
	.map(|owner| owner.subject)
	.ok_or(Stop::Refused(CollectionRefusal::NoPerson))?;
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
) -> Result<Uuid, Stop> {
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
) -> Result<Uuid, Stop> {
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
) -> Result<Uuid, Stop> {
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

pub(crate) async fn execute(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &aidash_domain::Run,
	_call_key: &str,
	name: &str,
	input: Value,
) -> aidash_application::Result<Value> {
	match dispatch(outside, f, run, name, input).await {
		Ok(value) => Ok(value),
		Err(Stop::Refused(refusal)) => Ok(DataRefusal::Collections(refusal).receipt()),
		Err(Stop::Error(error)) => Err(error),
	}
}

async fn dispatch(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &aidash_domain::Run,
	name: &str,
	input: Value,
) -> Result<Value, Stop> {
	let identity = resolve_caller_identity(outside, f, run).await?;
	let call_ctx = CallContext {
		run_id: Some(run.id),
		run_task_id: Some(run.task_id),
		app_version_id: None,
		script_tool_version: None,
		cause_event_id: None,
		// `record_write` is `Unsafe`: an uncertain call waits for a person instead.
		write_key: None,
	};
	match name {
		"collection_create" => {
			Box::pin(async {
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
				Ok::<Value, Stop>(serde_json::to_value(created)?)
			})
			.await
		}
		"collection_rule_set" => {
			Box::pin(async {
				let parsed: CollectionRuleSetInput = serde_json::from_value(input)?;
				let col_id = match parsed.action {
					RuleSetAction::ListViolations => {
						let read_caller =
							service::RecordsCaller::app(&identity, &call_ctx, None, true);
						resolve_collection_id(
							outside,
							f,
							read_caller,
							&parsed.node,
							&parsed.collection,
						)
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
						let field_path = parsed
							.field_path
							.ok_or(CollectionArguments::AddWithoutFieldPath)?;
						let rule_kind = parsed
							.rule_kind
							.ok_or(CollectionArguments::AddWithoutRuleKind)?;
						let spec = match rule_kind {
							RuleKindInput::Unique => {
								if parsed.value_type.is_some() || parsed.target_collection.is_some()
								{
									return Err(CollectionArguments::UniqueWithExtras.into());
								}
								CollectionRuleSpec::Unique
							}
							RuleKindInput::Required => {
								if parsed.value_type.is_some() || parsed.target_collection.is_some()
								{
									return Err(CollectionArguments::RequiredWithExtras.into());
								}
								CollectionRuleSpec::Required
							}
							RuleKindInput::Type => {
								if parsed.target_collection.is_some() {
									return Err(CollectionArguments::TypeWithTarget.into());
								}
								let value_type = parsed
									.value_type
									.ok_or(CollectionArguments::TypeWithoutValueType)?;
								CollectionRuleSpec::Type(value_type)
							}
							RuleKindInput::Reference => {
								if parsed.value_type.is_some() {
									return Err(CollectionArguments::ReferenceWithValueType.into());
								}
								let target = parsed
									.target_collection
									.ok_or(CollectionArguments::ReferenceWithoutTarget)?;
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
						Ok::<Value, Stop>(serde_json::to_value(rule)?)
					}
					RuleSetAction::Remove => {
						let rule_id = parsed
							.rule_id
							.ok_or(CollectionArguments::RemoveWithoutRuleId)?;
						service::remove_rule(outside, f, &identity, &parsed.node, col_id, rule_id)
							.await
							.map_err(map_tool_error)?;
						Ok(json!({ "removed": true, "rule_id": rule_id }))
					}
					RuleSetAction::ListViolations => {
						let read_caller =
							service::RecordsCaller::app(&identity, &call_ctx, None, true);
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
			})
			.await
		}
		"record_query" => {
			Box::pin(async {
				let parsed: RecordQueryInput = serde_json::from_value(input)?;
				let read_caller = service::RecordsCaller::app(&identity, &call_ctx, None, true);
				let col_id = resolve_collection_id(
					outside,
					f,
					read_caller,
					&parsed.node,
					&parsed.collection,
				)
				.await?;
				if let Some(target_record_id) = parsed.versions_of {
					if parsed.record_id.is_some()
						|| parsed.group_by.is_some()
						|| parsed.aggregates.is_some()
						|| parsed.filter.is_some()
						|| parsed.sort.is_some()
						|| parsed.include_references.is_some()
					{
						return Err(CollectionArguments::VersionsOfCombined.into());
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
						return Err(CollectionArguments::RecordIdCombined.into());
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
						return Err(CollectionArguments::AggregateCombined.into());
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
				Ok::<Value, Stop>(serde_json::to_value(page)?)
			})
			.await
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
					Box::pin(async {
						let col_id = resolve_collection_id_for_write(
							outside,
							f,
							&identity,
							&node,
							&collection,
						)
						.await?;
						let record = service::insert_record(
							outside, f, &identity, &node, col_id, id, &data, evidence, &call_ctx,
						)
						.await
						.map_err(map_tool_error)?;
						Ok::<Value, Stop>(serde_json::to_value(record)?)
					})
					.await
				}
				RecordWriteInput::Update {
					node,
					collection,
					id,
					expected_version,
					patch,
					evidence,
				} => {
					Box::pin(async {
						let col_id = resolve_collection_id_for_write(
							outside,
							f,
							&identity,
							&node,
							&collection,
						)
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
						Ok::<Value, Stop>(serde_json::to_value(record)?)
					})
					.await
				}
				RecordWriteInput::Delete {
					node,
					collection,
					id,
					expected_version,
					evidence,
				} => {
					Box::pin(async {
						let col_id = resolve_collection_id_for_write(
							outside,
							f,
							&identity,
							&node,
							&collection,
						)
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
						Ok::<Value, Stop>(serde_json::to_value(record)?)
					})
					.await
				}
				RecordWriteInput::Restore {
					node,
					collection,
					id,
					evidence,
				} => {
					Box::pin(async {
						let col_id = resolve_collection_id_for_admin(
							outside,
							f,
							&identity,
							&node,
							&collection,
						)
						.await?;
						let record = service::restore_record(
							outside, f, &identity, &node, col_id, id, evidence, &call_ctx,
						)
						.await
						.map_err(map_tool_error)?;
						Ok::<Value, Stop>(serde_json::to_value(record)?)
					})
					.await
				}
				RecordWriteInput::Batch {
					node,
					collection,
					operations,
					evidence,
				} => {
					Box::pin(async {
						let col_id = resolve_collection_id_for_write(
							outside,
							f,
							&identity,
							&node,
							&collection,
						)
						.await?;
						let outcomes = service::batch_write(
							outside,
							f,
							&identity,
							&node,
							col_id,
							&operations,
							evidence,
							&call_ctx,
						)
						.await
						.map_err(map_tool_error)?;
						Ok::<Value, Stop>(json!({ "outcomes": outcomes }))
					})
					.await
				}
			}
		}
		other => Err(Stop::Error(aidash_application::Error::Invalid(format!(
			"unknown collection tool '{other}'"
		)))),
	}
}

#[cfg(test)]
mod tests;
