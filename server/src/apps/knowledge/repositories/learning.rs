//! Candidate extraction reads complete canonical records, never caller prose or UI previews.
use super::{access::Lease, units};
use crate::database::lock_order::{self, GatewayLock, LockKey, LockMode, LockResource};
use crate::database::native;
use crate::{Error, Result};
use aidash_application::ports::semantic::visibility::SemanticDisclosureScope;
use aidash_domain::{
	Run,
	memory::{Bank, Evidence},
};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};

/// Split offloaded text at UTF-8 boundaries within one extraction's input-byte limit.
pub(crate) fn offload_parts(text: &str, max_part_bytes: usize) -> Vec<&str> {
	let mut parts = Vec::new();
	let (mut start, mut raw) = (0, 0);
	for (index, c) in text.char_indices() {
		if index > start && raw + c.len_utf8() > max_part_bytes {
			parts.push(&text[start..index]);
			(start, raw) = (index, 0);
		}
		raw += c.len_utf8();
	}
	parts.push(&text[start..]);
	parts.retain(|part| !part.trim().is_empty());
	parts
}

/// The stable text of a Completion Message.
pub(super) fn deliverable_text(message: &aidash_domain::Message) -> Result<String> {
	let completion = message
		.completion
		.as_ref()
		.ok_or_else(|| Error::Conflict("memory Deliverable source removed".into()))?;
	if completion.outcome == Some(aidash_domain::goal::TaskOutcome::CouldNot) {
		return Err(Error::Conflict(
			"memory Deliverable has a failed outcome".into(),
		));
	}
	Ok(serde_json::to_string(&json!({
		"task_id": completion.task_id,
		"outcome": completion.outcome,
		"text": message.content,
	}))?)
}

pub(super) async fn require_deliverable_source(
	lease: &mut Lease<'_>,
	message: &aidash_domain::Message,
) -> Result<()> {
	let Some(run) = message.run_id else {
		// Human Task completions are independent publications. A remote
		// agent's completion without a local Run lacks verifiable provenance.
		if let Some(access) = lease.access()
			&& !crate::apps::identity::repositories::approval_preferences::is_person(
				&access.snapshot.bundle,
				&message.sender,
			) {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		return Ok(());
	};
	let mut run_query = Query::select();
	run_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run)))
		.and_where(Expr::col("thread_id").eq(Expr::value(message.thread_id)));
	let keys = vec![LockKey::Uuid(run)];
	let behavior = lock_order::late(lease.tx(), LockResource::TaskExecutions, &keys);
	let record: Run = lock_order::queries::query_optional_record(
		lease.tx().as_mut(),
		LockResource::TaskExecutions,
		keys,
		LockMode::KeyShare,
		behavior,
		run_query,
	)
	.await?
	.ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	units::require_run_visible(lease.access(), record.metadata()).await?;
	// Completions cannot attribute individual statements to the external
	// result and its scope. The exact invocation has its own intake path.
	if super::external_memory::RunSources::load(lease, &record)
		.await?
		.has_external_invocation
	{
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied,
		));
	}
	Ok(())
}

/// A decision is not a standing grant. Context comes only from observed
/// inputs and non-OAuth action receipts of the same visible Run.
async fn approval_context(
	lease: &mut Lease<'_>,
	run: &Run,
	response: &Value,
	tool: Option<&str>,
) -> Result<aidash_domain::memory::dreaming::Rationale> {
	let ids: Vec<uuid::Uuid> = native::query_scalar(
		&Query::select()
			.column("message_id")
			.from("run_inputs")
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("message_id").is_not_null())
			.and_where(Expr::col("seq").lte(run.observed_input_seq))
			.order_by("seq", Order::Desc)
			.limit(8)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **lease.tx())
	.await?;
	let mut corrections = vec![];
	for id in ids {
		if !super::memory_reads::is_correction(lease, run.thread_id, id, 32).await? {
			continue;
		}
		let mut disclosure = super::disclosure::Disclosure { lease };
		if let Some(message) = disclosure.message(id, run.thread_id).await?
			&& disclosure.message_visible(&message).await?
		{
			corrections.push(
				json!({"message":id,"correction":message.content.chars().take(512).collect::<String>()}),
			);
		}
	}
	let mut actions = vec![];
	for row in native::query(
		&Query::select()
			.columns(["tool", "status"])
			.from("invocations")
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("connection_id").is_null())
			.order_by("created_at", Order::Desc)
			.order_by("idempotency_key", Order::Asc)
			.limit(8)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **lease.tx())
	.await?
	{
		actions.push(
			json!({"action":row.try_get::<String>("tool")?,"outcome":row.try_get::<String>("status")?}),
		);
	}
	let context = (!actions.is_empty() || !corrections.is_empty()).then(|| {
		format!(
			"Possible context for {}: {}. This does not establish the approver's intent.",
			tool.unwrap_or("the decision"),
			json!({"corrections":corrections,"actions":actions,"outcome":run.phase()})
		)
	});
	Ok(aidash_domain::memory::dreaming::Rationale::approval(
		response, context,
	))
}

pub(super) async fn human_response(
	lease: &mut Lease<'_>,
	thread: uuid::Uuid,
	id: uuid::Uuid,
) -> Result<(aidash_domain::HumanRequest, String)> {
	let mut hr_query = Query::select();
	hr_query
		.column(ColumnRef::Asterisk)
		.from(Alias::new("human_requests"))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)));
	let record: aidash_domain::HumanRequest = lock_order::queries::gateway_select_optional(
		lease.tx(),
		hr_query,
		GatewayLock::HumanResponse { id, thread }.late(),
	)
	.await?
	.map(|row| <aidash_domain::HumanRequest as crate::database::Record>::decode(&row))
	.transpose()?
	.ok_or_else(|| Error::Conflict("memory response source removed".into()))?;
	let person = record
		.answered_by
		.as_deref()
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))?;
	let run: Run = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(record.run_id)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **lease.tx())
	.await?;
	let access = lease.require_access()?;
	if !crate::apps::identity::repositories::approval_preferences::is_person(
		&access.snapshot.bundle,
		person,
	) {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::ActorNotAllowed,
		));
	}
	if !access.human_visible(&record).await? {
		return Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	units::require_run_visible(Some(access), run.metadata()).await?;
	let response = record.response.as_ref().ok_or(Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible,
	))?;
	let input = match record.kind.as_str() {
		"APPROVAL_REQUIRED" => {
			let approved = response.get("approved").and_then(Value::as_bool).ok_or(
				Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
			)?;
			let prompt: Value = serde_json::from_str(&record.prompt).unwrap_or_default();
			let tool = prompt.get("tool").and_then(Value::as_str);
			let rationale = approval_context(lease, &run, response, tool).await?;
			json!({
						   "kind": "historical_approval_decision",
			"rationale":rationale,
						   "tool": tool,
						   "approved": approved,
						   "created_at": record.created_at,
						   "instruction": "Record this as a past decision. Current authorization is evaluated separately."
					   })
		}
		"QUESTION" | "CONFIRMATION" | "INFORMATION_REQUEST" => {
			let answer = response
				.as_str()
				.or_else(|| response.get("text").and_then(Value::as_str))
				.or_else(|| response.get("answer").and_then(Value::as_str))
				.ok_or(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			json!({"kind":"human_feedback","question":record.prompt,"answer":answer})
		}
		_ => {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			));
		}
	};
	Ok((record, serde_json::to_string(&input)?))
}

/// The immutable Drive member is checked again in the publishing lease.
pub(super) struct DriveText {
	file: aidash_domain::drive::FileEvidence,
	text: Option<String>,
}

pub(super) async fn prepare_drive_file(
	lease: &mut Lease<'_>,
	thread: uuid::Uuid,
	proof: &aidash_domain::drive::FileEvidence,
) -> Result<(String, aidash_domain::drive::File)> {
	let access = lease.require_access()?;
	let tenant = access.identity.tenant.clone();
	let node = access.thread_node(thread).await?;
	let (_, file) = crate::apps::drives::repository::memory_file(access, &node, proof).await?;
	Ok((tenant, file))
}

pub(super) async fn drive_text_outside(
	store: &crate::store::Store,
	outside: &mut aidash_application::OutsideTx,
	tenant: &str,
	file: &aidash_domain::drive::File,
	proof: &aidash_domain::drive::FileEvidence,
	max_bytes: usize,
) -> Result<DriveText> {
	let text =
		crate::apps::drives::index::memory_text(store, outside, tenant, file, max_bytes).await?;
	Ok(DriveText {
		file: proof.clone(),
		text,
	})
}

/// Resolve the same revision the job selected. Preserve successful empty
/// sources without sending an empty request to a provider.
pub(super) async fn versioned_text(
	prepared: Option<DriveText>,
	lease: &mut Lease<'_>,
	bank: &Bank,
	source: &Evidence,
	max_bytes: usize,
) -> Result<Option<String>> {
	match source {
		Evidence::Message {
			id,
			revision,
			digest,
		} => {
			let mut disclosure = super::disclosure::Disclosure { lease };
			let message = disclosure
				.message(*id, bank.thread)
				.await?
				.ok_or_else(|| Error::Conflict("memory message source removed".into()))?;
			if !disclosure.message_visible(&message).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			if *revision != 1
				|| aidash_domain::semantic::indexing::content_digest(&message.content) != *digest
			{
				return Err(Error::Conflict("memory message source changed".into()));
			}
			let access = disclosure.lease.require_access()?;
			if message.run_id.is_some()
				|| message.idempotency_key.as_deref()
					== Some(format!("duty-mission:{}", message.thread_id).as_str())
				|| !crate::apps::identity::repositories::approval_preferences::is_person(
					&access.snapshot.bundle,
					&message.sender,
				) {
				return Ok(None);
			}
			if message.content.len() > max_bytes {
				return Err(Error::Invalid(
					"memory message exceeds its byte bound".into(),
				));
			}
			Ok(Some(message.content))
		}
		Evidence::Deliverable {
			id,
			revision,
			digest,
		} => {
			let mut disclosure = super::disclosure::Disclosure { lease };
			let message = disclosure
				.message(*id, bank.thread)
				.await?
				.ok_or_else(|| Error::Conflict("memory Deliverable source removed".into()))?;
			if !disclosure.message_visible(&message).await? {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				));
			}
			require_deliverable_source(lease, &message).await?;
			let text = deliverable_text(&message)?;
			if *revision != 1 || aidash_domain::semantic::indexing::content_digest(&text) != *digest
			{
				return Err(Error::Conflict("memory Deliverable source changed".into()));
			}
			if text.len() > max_bytes {
				return Err(Error::Invalid(
					"memory Deliverable exceeds its byte bound".into(),
				));
			}
			Ok(Some(text))
		}

		Evidence::HumanResponse {
			id,
			run_id,
			revision,
			digest,
		} => {
			let (record, text) = human_response(lease, bank.thread, *id).await?;
			if record.run_id != *run_id
				|| *revision != 1
				|| aidash_domain::semantic::indexing::content_digest(&text) != *digest
			{
				return Err(Error::Conflict("memory response source changed".into()));
			}
			if text.len() > max_bytes {
				return Err(Error::Invalid(
					"memory response exceeds its byte bound".into(),
				));
			}
			Ok(Some(text))
		}

		Evidence::ExternalCall { key, .. } => {
			let (current, text) = super::external_memory::source(lease, bank.thread, key).await?;
			if &current != source {
				return Err(Error::Conflict("memory external source changed".into()));
			}
			if text.len() > max_bytes {
				return Err(Error::Invalid(
					"memory external source exceeds its byte bound".into(),
				));
			}
			Ok(Some(text))
		}

		Evidence::DriveFile { file } => {
			let access = lease.require_access()?;
			let node = access.thread_node(bank.thread).await?;
			crate::apps::drives::repository::memory_file(access, &node, file).await?;
			let prepared =
				prepared
					.filter(|read| &read.file == file)
					.ok_or(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotVisible,
					))?;
			Ok(prepared.text)
		}
		_ => Err(Error::Invalid(
			"memory input needs a versioned source".into(),
		)),
	}
}

#[cfg(test)]
mod offload_part_tests {
	use super::*;
	use aidash_domain::{memory::Bounds, registry::bindings::memory_defaults};

	fn builtin_bounds() -> Bounds {
		let entry = memory_defaults::definitions()
			.unwrap()
			.into_iter()
			.find(|entry| entry.id == memory_defaults::MEMORY_ID)
			.unwrap();
		serde_json::from_value::<aidash_domain::memory::ProviderConfig>(entry.config)
			.unwrap()
			.policy
			.bounds
	}

	/// #852 decision 3: an intake offload (a single result over a quarter of the
	/// window) used to fail extraction outright. Each part must now fit one
	/// extraction as `Models::model` counts it, under the built-in policy.
	#[rstest::rstest]
	#[case::ascii(serde_json::to_string(&serde_json::json!([{"result": "row ".repeat(12_000)}])).unwrap())]
	#[case::escaped(serde_json::to_string(&serde_json::json!([{"result": "\u{1}\"".repeat(9_000)}])).unwrap())]
	#[case::longer_than_one_job_allowance(serde_json::to_string(&serde_json::json!([{"result": "末尾の情報".repeat(6_000)}])).unwrap())]
	#[case::multibyte(serde_json::to_string(&serde_json::json!([{"result": "記録".repeat(8_000)}])).unwrap())]
	fn intake_offload_splits_into_parts_that_each_fit_one_extraction(#[case] text: String) {
		// Arrange
		let bounds = builtin_bounds();
		assert!(text.len() > bounds.max_input_bytes);

		// Act
		let parts = offload_parts(&text, bounds.max_input_bytes);

		// Assert
		assert!(parts.len() > 1, "{} parts", parts.len());
		let mut offset = 0;
		for part in &parts {
			assert!(part.len() <= bounds.max_input_bytes);
			// Parts are consecutive slices of the range text.
			assert_eq!(&text[offset..offset + part.len()], *part);
			offset += part.len();
		}
		assert_eq!(offset, text.len());
	}

	#[test]
	fn a_range_within_one_extraction_stays_whole() {
		let text = serde_json::to_string(&serde_json::json!([{"result": "short"}])).unwrap();
		assert_eq!(
			offload_parts(&text, builtin_bounds().max_input_bytes),
			vec![text.as_str()]
		);
	}
}
