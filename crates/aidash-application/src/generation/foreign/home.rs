//! Durable Home intents and prepared subjects share the current authority policy.
use super::home_authority;
use crate::{
	Error, Result,
	ports::generation::foreign::home::{HomeGenerationRepository, HomeGenerationScope},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	TaskStatus,
	generation::intent::{Input, Intent, Prepared},
	identity::Principal,
	policy::{Subject, SubjectKind},
};
use serde_json::json;
use uuid::Uuid;

pub async fn with_lease<'o, T: Send + 'static>(
	outside: &'o mut crate::OutsideTx,
	repository: &'o dyn HomeGenerationRepository,
	source: &'o str,
	id: Uuid,
	exclusive: bool,
	work: impl for<'s> FnOnce(
		&'s mut dyn HomeGenerationScope,
		&'s Intent,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	if exclusive {
		// The Task's Read dependencies may need other Nodes, which cannot be
		// asked while this session holds the policy row exclusively. A shared
		// session makes that check first; the gap before the lock is
		// milliseconds, and the next Read Recheck stops a Run whose reads were
		// revoked (#751).
		in_live(outside, repository, source, id, false, |_, _, _| {
			Box::pin(async { Ok(()) })
		})
		.await?;
	}
	in_live(outside, repository, source, id, exclusive, work).await
}

/// One session of [`with_lease`] in the requested mode.
async fn in_live<'o, T: Send + 'static>(
	outside: &'o mut crate::OutsideTx,
	repository: &'o dyn HomeGenerationRepository,
	source: &'o str,
	id: Uuid,
	exclusive: bool,
	work: impl for<'s> FnOnce(
		&'s mut dyn HomeGenerationScope,
		&'s Intent,
		crate::outside_tx::Within<'s, 'o>,
	) -> futures_util::future::BoxFuture<'s, Result<T>>
	+ Send
	+ 'o,
) -> Result<T> {
	let record = repository.load(outside, id).await?;
	let intent: Intent = serde_json::from_value(record.binding.clone())?;
	if record.cancelled
		|| intent.target_node != source
		|| intent.expires_at <= repository.now()
		|| repository
			.receiver()
			.is_some_and(|receiver| intent.home_node != receiver)
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let (record, intent) = (&record, &intent);
	crate::ports::generation::foreign::home::in_saved(
		repository,
		outside,
		record,
		exclusive,
		move |scope, _within| {
			Box::pin(async move {
				let current = scope.current(id).await?;
				if current.cancelled
					|| current.binding != record.binding
					|| current.subject_chain != record.subject_chain
					|| current.credential_id != record.credential_id
				{
					return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
				}
				scope.replace_subjects(record.subject_chain.clone());
				let task = if exclusive {
					scope.task_row(intent.task.id).await?
				} else {
					scope.task(intent.task.id).await?
				};
				if task.revision != intent.task.revision || task.status != TaskStatus::Open {
					return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
				}
				home_authority(scope, &task, source, &intent.policy_id).await?;
				if intent.home_node != scope.home_address()
					|| scope.lineage(repository.node_id()).await? != intent.lineage
				{
					return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
				}
				work(scope, intent, std::marker::PhantomData).await
			})
		},
	)
	.await
}

pub async fn request(
	outside: &mut crate::OutsideTx,
	repository: &dyn HomeGenerationRepository,
	task_id: Uuid,
	input: Input,
) -> Result<Prepared> {
	let Some(Principal::Subject { tenant, subject }) = repository.principal() else {
		return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
	};
	input.validate(repository.node_id())?;
	let input_ref = &input;
	let home_node =
		crate::ports::generation::foreign::home::in_scope(repository, outside, move |scope, _| {
			Box::pin(async move {
				scope.inherit_task_origin(task_id).await?;
				let task = scope.task(task_id).await?;
				if task.status != TaskStatus::Open {
					return Err(Error::Conflict("task is already assigned".into()));
				}
				home_authority(scope, &task, &input_ref.node_id, &input_ref.policy_id).await?;
				let home = scope.home_address();
				if input_ref.node_id == home {
					return Err(Error::Invalid("invalid remote generation intent".into()));
				}
				let intent = Intent {
					id: input_ref.id,
					home_node: home.clone(),
					source_tenant: tenant.clone(),
					source_subject: subject.clone(),
					task,
					target_node: input_ref.node_id.clone(),
					policy_id: input_ref.policy_id.clone(),
					policy_revision: input_ref.policy_revision,
					lineage: scope.lineage(repository.node_id()).await?,
					reason: input_ref.reason.clone(),
					ttl_seconds: input_ref.ttl_seconds,
					expires_at: repository.now() + chrono::Duration::seconds(input_ref.ttl_seconds),
				};
				scope.insert(&intent).await?;
				let saved = scope.saved(input_ref.id).await?;
				let old: Intent = serde_json::from_value(saved.binding)?;
				let mut expected = intent;
				expected.expires_at = old.expires_at;
				let authority = scope.authority();
				if saved.cancelled
					|| saved.tenant != *tenant
					|| saved.credential_id != authority.credential_id
					|| saved.subject_chain != authority.subjects
					|| json!(expected) != json!(old)
				{
					return Err(Error::Conflict(
						"generation intent already binds different authority or policy".into(),
					));
				}
				Ok(home)
			})
		})
		.await?;
	let prepared = repository
		.prepare(&home_node, &input.node_id, input.id)
		.await?;
	if prepared.intent_id != input.id || prepared.node_id != input.node_id {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	if prepared.prepared
		&& matches!(
			prepared.status.phase(true),
			aidash_domain::generation::lifecycle::Phase::Prepared
				| aidash_domain::generation::lifecycle::Phase::Active
		) {
		let agent_subject = aidash_domain::agent_subject(
			&input.node_id,
			&prepared.agent.id,
			&prepared.agent.version,
		);
		let remote_node = input.node_id.clone();
		let home_for_parse = home_node.clone();
		with_lease(
			outside,
			repository,
			&input.node_id,
			input.id,
			true,
			move |scope, intent, _| {
				Box::pin(async move {
					let value = Subject {
						kind: SubjectKind::Agent,
						node: Some(aidash_domain::nodes::NodeAddress::parse(&home_for_parse)?.node),
						roles: Default::default(),
						groups: Default::default(),
						attributes: json!({"generation_intent":intent.id,"remote_node":remote_node}),
						enabled: true,
						delegated_by: scope.authority().subjects.last().cloned(),
					};
					if let Some(old) = scope.snapshot().bundle.subjects.get(&agent_subject) {
						if json!(old) != json!(value) {
							return Err(Error::Conflict(
								"prepared executor subject already differs".into(),
							));
						}
					} else {
						scope
							.snapshot_mut()
							.bundle
							.subjects
							.insert(agent_subject, value);
						scope.snapshot().bundle.validate()?;
						scope.snapshot_mut().revision =
							scope.snapshot().revision.checked_add(1).ok_or_else(|| {
								Error::Invalid("authorization revision exhausted".into())
							})?;
						scope.save_snapshot().await?;
					}
					Ok(())
				})
			},
		)
		.await?;
	}
	Ok(prepared)
}

pub async fn describe(
	outside: &mut crate::OutsideTx,
	repository: &dyn HomeGenerationRepository,
	source: &str,
	id: Uuid,
) -> Result<Intent> {
	with_lease(outside, repository, source, id, false, |_, intent, _| {
		Box::pin(async move { Ok(intent.clone()) })
	})
	.await
}

#[cfg(test)]
mod tests;

/// Cancellation requires management authority without disclosing stored execution context.
pub async fn cancel(
	outside: &mut crate::OutsideTx,
	repository: &dyn HomeGenerationRepository,
	maintenance: &dyn crate::ports::generation::foreign::maintenance::ForeignGenerationMaintenance,
	task: Uuid,
	id: Uuid,
) -> Result<bool> {
	let Some(Principal::Subject { tenant, .. }) = repository.principal() else {
		return Err(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed));
	};
	let record = repository.load(outside, id).await?;
	let intent: Intent = serde_json::from_value(record.binding)?;
	if intent.task.id != task
		|| record.tenant != *tenant
		|| Some(record.credential_id) != repository.credential_id()
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	crate::ports::generation::foreign::home::in_scope(repository, outside, move |scope, _| {
		Box::pin(async move {
			scope
				.require(
					&scope.resource(
						"task",
						&task.to_string(),
						json!({"thread_id":intent.task.thread_id}),
					),
					"task.delegate",
				)
				.await?;
			scope.set_cancelled(id).await
		})
	})
	.await?;
	if let Err(error) =
		super::maintenance::deliver_cancel(outside, maintenance, id, &intent.target_node).await
	{
		maintenance.warn_cancel(id, &error, false);
	}
	Ok(true)
}
