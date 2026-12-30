//! Home manages remote work with current authority and releases source locks before peer RPCs.
use crate::{
	Error, OutsideTx, Result, TaskGroup,
	ports::authorization::home::{HomeRepository, HomeScope},
};
use aidash_domain::ForbiddenReason;
use aidash_domain::coordination::task::TaskRefusal;
use aidash_domain::{
	NewTask, Task, TaskStatus,
	federation::{
		Delegation,
		execution::{
			PrepareInput, Refusal,
			admission::{
				Activation, Admission, Declined, Message, MessageReceipt, RemoteExecutionControl,
			},
			home::{FollowUpInput, Grant, Liveness, Status},
		},
	},
	nonempty,
	registry::EntityRef,
	semantic::{
		Failure,
		recovery::Recovery,
		remote::{Binding, Request, status::Provenance},
	},
};
use futures_util::future::BoxFuture;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::sync::Semaphore;
use uuid::Uuid;

async fn with_scope<'o, R: HomeRepository, T: Send + 'static>(
	repository: &'o R,
	work: impl for<'s> FnOnce(&'s mut dyn HomeScope) -> BoxFuture<'s, Result<T>> + Send + 'static,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_scope(Box::new(move |scope| {
			Box::pin(async move {
				let value = work(scope).await?;
				*slot_for_work.lock().expect("home scope slot") = Some(value);
				Ok(())
			})
		}))
		.await?;
	slot.lock()
		.expect("home scope slot")
		.take()
		.ok_or_else(|| Error::Internal("source scope accepted a rejected effect".into()))
}

async fn with_description<'o, R: HomeRepository, T: Send + 'static>(
	outside: &'o mut OutsideTx,
	repository: &'o R,
	node: &str,
	grant: Uuid,
	work: impl for<'s> FnOnce(
		&'s mut dyn HomeScope,
		aidash_domain::federation::execution::Description,
	) -> BoxFuture<'s, Result<T>>
	+ Send
	+ 'static,
) -> Result<T> {
	let slot = Arc::new(Mutex::new(None::<T>));
	let slot_for_work = Arc::clone(&slot);
	repository
		.with_description(
			outside,
			node.to_owned(),
			grant,
			Box::new(move |scope, description| {
				Box::pin(async move {
					let value = work(scope, description).await?;
					*slot_for_work.lock().expect("home description slot") = Some(value);
					Ok(())
				})
			}),
		)
		.await?;
	slot.lock()
		.expect("home description slot")
		.take()
		.ok_or_else(|| Error::Internal("source scope accepted a rejected effect".into()))
}

fn subject<R: HomeRepository>(
	repository: &R,
) -> Result<aidash_domain::identity::execution::ExecutionPrincipal> {
	repository
		.identity()
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::ActorNotAllowed))
}
async fn managed_task(scope: &mut dyn HomeScope, id: Uuid, read: bool) -> Result<Task> {
	scope.hold_task(id).await?;
	if read {
		return scope.task_read(id).await;
	}
	let task = scope
		.control_task(id, false)
		.await?
		.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let resource = scope.task_resource(&task).await?;
	scope.require(&resource, "task.delegate").await?;
	Ok(task)
}
async fn requester<R: HomeRepository>(
	repository: &R,
	task: Uuid,
	grant: Uuid,
	read: bool,
) -> Result<Grant> {
	subject(repository)?;
	with_scope(repository, move |scope| {
		Box::pin(async move {
			let task_resource = managed_task(scope, task, read).await?;
			let resource = scope.task_resource(&task_resource).await?;
			scope.require(&resource, "task.delegate").await?;
			scope
				.requester_grant(task, grant)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))
		})
	})
	.await
}
// A remote status pass can query a page of Home grants concurrently.
const HOME_GRANT_PAGE: usize = 25;

pub async fn message<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	id: Uuid,
	input: Message,
) -> Result<MessageReceipt> {
	nonempty(&input.content, "run message")?;
	subject(repository)?;
	let grant = requester(repository, task, id, true).await?;
	let admission = with_scope(repository, move |scope| {
		Box::pin(async move {
			scope.hold_task(task).await?;
			let task = scope.task_read(task).await?;
			let resource = scope.thread(task.thread_id).await?;
			scope.require(&resource, "message.create").await?;
			let binding = scope
				.binding(id)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			let run = scope.resource("run", binding.admission_id, resource.attributes);
			scope.require(&run, "run.message").await?;
			Ok(binding.admission_id)
		})
	})
	.await?;
	let receipt: MessageReceipt = repository
		.request(
			outside,
			grant.thread_id,
			&grant.node_id,
			&format!("/scoped/execution/admissions/{admission}/messages"),
			&json!({"grant_id":id,"message":input}),
		)
		.await?;
	if receipt.id != input.id || receipt.run_id != admission || !receipt.accepted {
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(receipt)
}
/// A person on the Home declines the call a remote Run is paused on (#763). The requester needs
/// what `control` needs for a resume; anyone else needs `run.decline_call` and may read the Task.
pub async fn decline_call<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	id: Uuid,
	call: &str,
	rest_of_run: bool,
) -> Result<Activation> {
	if call.is_empty() || call.len() > 256 {
		return Err(Error::Invalid("call key is empty or too long".into()));
	}
	let identity = subject(repository)?;
	let grant = with_scope(repository, move |scope| {
		Box::pin(async move { scope.task_grant(task, id).await })
	})
	.await?
	.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
	let own = grant.tenant == identity.tenant && grant.root_subject == identity.subject;
	if own {
		requester(repository, task, id, true).await?;
	}
	let (admission, thread) = with_scope(repository, move |scope| {
		Box::pin(async move {
			let task = if own {
				managed_task(scope, task, true).await?
			} else {
				scope.hold_task(task).await?;
				scope.task_read(task).await?
			};
			let resource = scope.task_resource(&task).await?;
			let binding = scope
				.binding(id)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			let run = scope.resource("run", binding.admission_id, resource.attributes);
			scope
				.require(
					&run,
					if own {
						"run.control"
					} else {
						"run.decline_call"
					},
				)
				.await?;
			Ok((binding.admission_id, task.thread_id))
		})
	})
	.await?;
	if !serde_json::from_value::<Binding>(grant.semantic.clone())?.disabled() {
		let subject = identity.subject.clone();
		with_description(
			outside,
			repository,
			&grant.node_id,
			id,
			move |authority, description| {
				Box::pin(async move {
					authority
						.resume_semantic(id, admission, description.task.thread_id, &subject)
						.await
				})
			},
		)
		.await?;
	}
	let mut input = json!({"grant_id":id,"call":call});
	if rest_of_run {
		input["rest_of_run"] = json!(true);
	}
	let declined: Declined = repository
		.request(
			outside,
			grant.thread_id,
			&grant.node_id,
			&format!("/scoped/execution/admissions/{admission}/declined-calls"),
			&input,
		)
		.await?;
	let activation = declined.activation;
	if activation.grant_id != id
		|| activation.admission_id != admission
		|| activation.run_id != admission
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	// The receiver's event does not name the person; this one does.
	let call = call.to_owned();
	let tool = declined.tool;
	let kind = declined.kind;
	let by = identity.subject;
	with_scope(repository, move |scope| {
		Box::pin(async move {
			scope
				.call_declined(
					thread,
					json!({
						"task_id": task,
						"grant_id": id,
						"run_id": admission,
						"call": call,
						"tool": tool,
						"kind": kind,
						"by": by,
						"rest_of_run": rest_of_run,
					}),
				)
				.await
		})
	})
	.await?;
	Ok(activation)
}
/// The grant and its remote Run for an answer to a Federation tool ask. The caller has already
/// decided that the person holds the Home's list permission for this registration, which is what
/// lets someone who may not control the Run answer it (ADR 0118, amended).
async fn answered_grant<R: HomeRepository>(
	repository: &R,
	task: Uuid,
	id: Uuid,
) -> Result<(Grant, Uuid)> {
	subject(repository)?;
	with_scope(repository, move |scope| {
		Box::pin(async move {
			let grant = scope
				.task_grant(task, id)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			let binding = scope
				.binding(id)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			Ok((grant, binding.admission_id))
		})
	})
	.await
}
/// Resume the remote Run of `grant` the way a person's resume does, after the Home's lists changed.
async fn resume_grant<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	grant: &Grant,
	admission: Uuid,
	by: &str,
	tool_ask: &aidash_domain::federation::execution::admission::ToolAskTarget,
) -> Result<Activation> {
	if !serde_json::from_value::<Binding>(grant.semantic.clone())?.disabled() {
		let grant_id = grant.id;
		let by = by.to_owned();
		with_description(
			outside,
			repository,
			&grant.node_id,
			grant_id,
			move |authority, description| {
				Box::pin(async move {
					authority
						.resume_semantic(grant_id, admission, description.task.thread_id, &by)
						.await
				})
			},
		)
		.await?;
	}
	let activation: Activation = repository
		.request(
			outside,
			grant.thread_id,
			&grant.node_id,
			&format!("/scoped/execution/admissions/{admission}/control"),
			&json!({"grant_id":grant.id,"action":RemoteExecutionControl::Resume,"tool_ask":tool_ask}),
		)
		.await?;
	if activation.grant_id != grant.id
		|| activation.admission_id != admission
		|| activation.run_id != admission
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	Ok(activation)
}
/// The Home's people allowed the paused tool, so the remote Run of `id` goes on. Resuming before
/// the receiving Node answers its own ask pauses the Run again, which is not a loop: each pause
/// waits for the people who lack the tool.
pub async fn resume_after_tool_answer<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	id: Uuid,
	tool_ask: &aidash_domain::federation::execution::admission::ToolAskTarget,
) -> Result<Activation> {
	let identity = subject(repository)?;
	let (grant, admission) = answered_grant(repository, task, id).await?;
	resume_grant(
		outside,
		repository,
		&grant,
		admission,
		&identity.subject,
		tool_ask,
	)
	.await
}
/// The Home's people decline the call a remote Run is paused on because the Home's Request lacks
/// its tool (ADR 0139). Like [`decline_call`] but decided by the Home's list permission rather than
/// by the Run's.
pub async fn decline_tool_ask<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	id: Uuid,
	call: &str,
	key: &str,
) -> Result<Activation> {
	if call.is_empty() || call.len() > 256 {
		return Err(Error::Invalid("call key is empty or too long".into()));
	}
	let identity = subject(repository)?;
	let (grant, admission) = answered_grant(repository, task, id).await?;
	if !serde_json::from_value::<Binding>(grant.semantic.clone())?.disabled() {
		let subject = identity.subject.clone();
		with_description(
			outside,
			repository,
			&grant.node_id,
			id,
			move |authority, description| {
				Box::pin(async move {
					authority
						.resume_semantic(id, admission, description.task.thread_id, &subject)
						.await
				})
			},
		)
		.await?;
	}
	let declined: Declined = repository
		.request(
			outside,
			grant.thread_id,
			&grant.node_id,
			&format!("/scoped/execution/admissions/{admission}/declined-calls"),
			&json!({"grant_id":id,"call":call,"tool_ask_key":key}),
		)
		.await?;
	let activation = declined.activation;
	if activation.grant_id != id
		|| activation.admission_id != admission
		|| activation.run_id != admission
	{
		return Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope));
	}
	let thread_id = grant.thread_id;
	let call = call.to_owned();
	let tool = declined.tool;
	let kind = declined.kind;
	let by = identity.subject;
	with_scope(repository, move |scope| {
		Box::pin(async move {
			scope
				.call_declined(
					thread_id,
					json!({
						"task_id": task,
						"grant_id": id,
						"run_id": admission,
						"call": call,
						"tool": tool,
						"kind": kind,
						"by": by,
						"rest_of_run": false,
						"tool_ask": true,
					}),
				)
				.await
		})
	})
	.await?;
	Ok(activation)
}
pub async fn control<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	id: Uuid,
	action: RemoteExecutionControl,
) -> Result<Activation> {
	let identity = subject(repository)?;
	let is_resume = matches!(
		action,
		RemoteExecutionControl::Resume
			| RemoteExecutionControl::ResumeSettlement { .. }
			| RemoteExecutionControl::Recompact { .. }
	);
	let grant = requester(repository, task, id, is_resume).await?;
	let recompact = matches!(action, RemoteExecutionControl::Recompact { .. });
	let admission = with_scope(repository, move |scope| {
		Box::pin(async move {
			if recompact && !scope.is_human() {
				return Err(Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::PolicyDenied,
				));
			}
			let task = managed_task(scope, task, is_resume).await?;
			let resource = scope.task_resource(&task).await?;
			let binding = scope.binding(id).await?.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::CrossNodeGrantRevoked,
			))?;
			let run = scope.resource("run", binding.admission_id, resource.attributes);
			scope.require(&run, "run.control").await?;
			Ok(binding.admission_id)
		})
	})
	.await?;
	if is_resume && !serde_json::from_value::<Binding>(grant.semantic.clone())?.disabled() {
		let subject = identity.subject.clone();
		with_description(
			outside,
			repository,
			&grant.node_id,
			id,
			move |authority, description| {
				Box::pin(async move {
					authority
						.resume_semantic(id, admission, description.task.thread_id, &subject)
						.await
				})
			},
		)
		.await?;
	}
	let result = repository
		.request(
			outside,
			grant.thread_id,
			&grant.node_id,
			&format!("/scoped/execution/admissions/{admission}/control"),
			&json!({"grant_id":id,"action":action}),
		)
		.await?;
	if matches!(action, RemoteExecutionControl::Cancel) {
		// Receiver stop precedes Home ledger closure. No source row locks span that RPC.
		let grant_for_cancel = grant.clone();
		with_scope(repository, move |scope| {
			Box::pin(async move {
				// Take the grant lease before the Task, as Home command writers do.
				// A failed authorization recheck rolls back the revocation.
				scope.hold_task(task).await?;
				scope.revoke(id).await?;
				let current = scope
					.control_task(task, true)
					.await?
					.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
				let resource = scope.task_resource(&current).await?;
				scope.require(&resource, "task.delegate").await?;
				let run = scope.resource("run", admission, resource.attributes);
				scope.require(&run, "run.control").await?;
				scope.close_human_requests(id, admission).await?;
				if !matches!(
					current.status,
					TaskStatus::Cancelled | TaskStatus::Completed | TaskStatus::Failed
				) {
					let keys = scope.delivered_inputs(task, admission).await?;
					let owner = aidash_domain::agent_subject(
						&grant_for_cancel.node_id,
						&grant_for_cancel.prepared()?.agent.id,
						&grant_for_cancel.prepared()?.agent.version,
					);
					let cancelled = scope
						.cancel_task(task, current.revision, &owner, admission, &keys)
						.await?;
					scope.binding_revision(id, cancelled.revision).await?;
				}
				Ok(())
			})
		})
		.await?;
	}
	Ok(result)
}
fn semantic_failure(error: &Error) -> Failure {
	match error {
		Error::RemoteSemantic(reason) => *reason,
		// The error comes from the peer's status reply, whose 404 used to read as `Forbidden`.
		Error::ForbiddenBecause(_) | Error::Unauthorized | Error::NotFound(_) => Failure::Authority,
		Error::Invalid(_) => Failure::Configuration,
		_ => Failure::Unavailable,
	}
}
pub async fn list<R: HomeRepository + 'static>(
	outside: &mut OutsideTx,
	repository: Arc<R>,
	task: Uuid,
) -> Result<Vec<Status>> {
	subject(repository.as_ref())?;
	let (grants, requester_denied) = match with_scope(repository.as_ref(), move |scope| {
		Box::pin(async move {
			let grants = scope.grants(task).await?;
			if !grants.is_empty() {
				managed_task(scope, task, false).await?;
			}
			Ok(grants)
		})
	})
	.await
	{
		Ok(grants) => (grants, false),
		Err(Error::ForbiddenBecause(_)) => (vec![], true),
		Err(error) => return Err(error),
	};
	let has_requester_grants = !grants.is_empty();
	let task_read_denied_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let denied_for_holder = Arc::clone(&task_read_denied_flag);
	let holder_result = with_scope(repository.as_ref(), move |scope| {
		Box::pin(async move {
			if let Err(error) = scope.task_read(task).await {
				denied_for_holder.store(error.is_forbidden(), std::sync::atomic::Ordering::Relaxed);
				return Err(error);
			}
			scope.holder_grants(task).await
		})
	})
	.await;
	let task_read_denied = task_read_denied_flag.load(std::sync::atomic::Ordering::Relaxed);
	let holder_grants = match holder_result {
		Ok(grants) => grants,
		Err(error) if has_requester_grants => {
			tracing::warn!(%error, "holder grant lookup failed");
			vec![]
		}
		Err(Error::ForbiddenBecause(_)) if task_read_denied => vec![],
		Err(error) => return Err(error),
	};
	let semaphore = Arc::new(Semaphore::new(HOME_GRANT_PAGE));
	let mut grant_group = TaskGroup::new();
	for grant in grants {
		let repository = Arc::clone(&repository);
		let semaphore = Arc::clone(&semaphore);
		grant_group.spawn_root(outside, move |child| {
			Box::pin(async move {
				let _permit = semaphore
					.acquire_owned()
					.await
					.expect("home grant semaphore remains open");
				// Home-owned continuations have their own bounded read, completed before
				// peer RPC so a slow receiver cannot hide an already durable request.
				let requests = tokio::time::timeout(
					std::time::Duration::from_secs(2),
					with_scope(repository.as_ref(), move |scope| {
						Box::pin(async move {
							scope
								.requester_grant(task, grant.id)
								.await?
								.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
							// The requests are shown under the Thread, which ranks before
							// the binding (ADR 0256).
							let read = scope.task_read(task).await?;
							scope.thread(read.thread_id).await?;
							match scope.binding(grant.id).await? {
								Some(bound) => Ok((
									Some(bound.admission_id),
									scope.human_requests(grant.id, bound.admission_id).await?,
								)),
								None => Ok((None, vec![])),
							}
						})
					}),
				)
				.await;
				// RPC and authority recheck share the original total two-second per-grant budget.
				let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
				// Run the timed RPC on a separately owned, drained token so
				// timeout cancellation cannot poison `child` before `semantic_status`.
				let request_repository = Arc::clone(&repository);
				let request_thread = grant.thread_id;
				let request_node = grant.node_id.clone();
				let request_grant = grant.id;
				let mut request_task =
					crate::task_group::spawn_isolated_root(child, move |req_outside| {
						Box::pin(async move {
							request_repository
								.request(
									req_outside,
									request_thread,
									&request_node,
									"/scoped/execution/status",
									&json!({"grant_id":request_grant}),
								)
								.await
						})
					});
				let mut status: Result<Option<Activation>> =
					match tokio::time::timeout_at(deadline, request_task.try_wait()).await {
						Ok(Ok(output)) => {
							output.apply_refusal_note();
							output.value
						}
						Ok(Err(_)) | Err(_) => {
							request_task.abort_and_join().await;
							Err(Error::upstream(
								crate::upstream::Service::Federation,
								"read remote status",
								"remote status unavailable",
							))
						}
					};
				// Keep terminal evidence even if a later semantic read is unavailable.
				let ended = status
					.as_ref()
					.ok()
					.and_then(Option::as_ref)
					.filter(|activation| !activation.recoverable())
					.cloned();
				let binding: Binding = serde_json::from_value(grant.semantic.clone())?;
				let mut reason = status
					.as_ref()
					.ok()
					.and_then(|s| s.as_ref())
					.and_then(|s| s.semantic_reason);
				if !binding.disabled() {
					if let Err(error) = &status {
						reason = Some(semantic_failure(error));
					} else {
						let grant_id = grant.id;
						let allowed = tokio::time::timeout_at(
							deadline,
							with_scope(repository.as_ref(), move |reader| {
								Box::pin(async move {
									reader.remote_semantic_sources(grant_id).await?;
									reader.grant_output_visible(grant_id).await
								})
							}),
						)
						.await;
						match allowed {
							Ok(Ok(true)) => {}
							Ok(Err(Error::RemoteSemantic(failure))) => reason = Some(failure),
							Ok(_) => reason = Some(Failure::Authority),
							Err(_) => {
								reason = Some(Failure::Unavailable);
								status = Err(Error::upstream(
									crate::upstream::Service::Federation,
									"read remote status",
									"remote status unavailable",
								));
							}
						}
					}
				}
				let (admission, mut human_requests) = match requests {
					Ok(Ok(value)) => value,
					Ok(Err(_)) | Err(_) => {
						status = Err(Error::upstream(
							crate::upstream::Service::Federation,
							"read remote status",
							"remote status unavailable",
						));
						if !binding.disabled() {
							reason = Some(Failure::Unavailable);
						}
						(None, vec![])
					}
				};
				let ended_admission = admission.filter(|id| {
					ended.as_ref().is_some_and(|activation| {
						activation.grant_id == grant.id
							&& activation.admission_id == *id
							&& activation.run_id == *id
					})
				});
				let cleanup_failed = if ended.is_some() {
					let closed = tokio::time::timeout_at(deadline, async {
						let admission = ended_admission.ok_or_else(|| {
							Error::Internal("an ended Run has no admission".into())
						})?;
						let grant_id = grant.id;
						with_scope(repository.as_ref(), move |scope| {
							Box::pin(async move {
								scope.close_human_requests(grant_id, admission).await
							})
						})
						.await?;
						// Release the journal lock before re-evaluating read authority.
						with_scope(repository.as_ref(), move |reader| {
							Box::pin(
								async move { reader.human_requests(grant_id, admission).await },
							)
						})
						.await
					})
					.await
					.unwrap_or_else(|_| {
						Err(Error::upstream(
							crate::upstream::Service::Federation,
							"close remote questions",
							"remote question cleanup timed out",
						))
					});
					match closed {
						Ok(requests) => {
							human_requests = requests;
							false
						}
						Err(error) => {
							tracing::warn!(grant = %grant.id, %error, "could not close remote questions");
							status = Err(error);
							human_requests.clear();
							if !binding.disabled() {
								reason = Some(Failure::Unavailable);
							}
							true
						}
					}
				} else {
					false
				};
				let mut semantic = if cleanup_failed {
					aidash_domain::semantic::remote::status::project(&binding, reason, None)?
				} else {
					repository
						.semantic_status(child, grant.id, &binding, reason)
						.await?
				};
				// A cancelled or finished remote Run keeps its cause visible but, like the
				// local management view, offers no action that would resume it. A paused
				// remote Run claims no retry, so like a paused local Run it has none
				// scheduled.
				match status.as_ref().ok().and_then(Option::as_ref) {
					_ if ended_admission.is_some() => semantic.recovery = None,
					Some(activation) if activation.requires_attention() => {
						semantic.recovery = semantic
							.recovery
							.map(|recovery| Recovery::new(recovery.cause, false));
					}
					_ => {}
				}
				let mut execution = status.as_ref().ok().cloned().flatten();
				// The paused call is shown only to a caller who may decline it; `list` already
				// narrowed these grants to the requester, whose check is `run.control`.
				if execution
					.as_ref()
					.is_some_and(|activation| activation.declinable_call.is_some())
				{
					let grant_id = grant.id;
					let allowed = with_scope(repository.as_ref(), move |scope| {
						Box::pin(async move {
							let task = scope.task_read(task).await?;
							let resource = scope.task_resource(&task).await?;
							let binding = scope
								.binding(grant_id)
								.await?
								.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
							let run =
								scope.resource("run", binding.admission_id, resource.attributes);
							scope.may(&run, "run.control").await
						})
					})
					.await
					.unwrap_or(false);
					if !allowed && let Some(activation) = execution.as_mut() {
						activation.declinable_call = None;
					}
				}
				Ok::<Status, Error>(Status {
					requester: true,
					human_requests,
					semantic,
					grant: grant.prepared()?,
					unavailable: status.is_err(),
					execution,
				})
			})
		});
	}
	let results: Vec<Result<Status>> = grant_group
		.join_all_ordered()
		.await
		.into_iter()
		.map(|item| {
			item.apply_refusal_note();
			item.value
		})
		.collect();
	let mut result: Vec<Status> = results.into_iter().collect::<Result<_>>()?;
	let mut holder_group = TaskGroup::new();
	for grant in holder_grants {
		let repository = Arc::clone(&repository);
		let semaphore = Arc::clone(&semaphore);
		holder_group.spawn_root(outside, move |child| {
			Box::pin(async move {
				let _permit = semaphore
					.acquire_owned()
					.await
					.expect("home grant semaphore remains open");
				if !holder_may_decline(repository.as_ref(), task, grant.id).await? {
					return Ok::<Option<Status>, Error>(None);
				}
				let status: Result<Option<Activation>> = tokio::time::timeout(
					std::time::Duration::from_secs(2),
					repository.request(
						child,
						grant.thread_id,
						&grant.node_id,
						"/scoped/execution/status",
						&json!({"grant_id":grant.id}),
					),
				)
				.await
				.unwrap_or_else(|_| {
					Err(Error::upstream(
						crate::upstream::Service::Federation,
						"read remote status",
						"remote status unavailable",
					))
				});
				let Ok(Some(activation)) = status else {
					return Ok(None);
				};
				if !activation.requires_attention() {
					return Ok(None);
				}
				if activation.declinable_call.is_none() {
					return Ok(None);
				}
				// Authority or the grant may have changed while the peer RPC was in flight.
				if !holder_may_decline(repository.as_ref(), task, grant.id).await? {
					return Ok(None);
				}
				Ok(Some(Status {
					requester: false,
					grant: grant.prepared()?,
					execution: Some(activation),
					unavailable: false,
					human_requests: vec![],
					semantic: aidash_domain::semantic::remote::status::Status {
						state: "disabled".into(),
						reason: None,
						operation_id: None,
						retry_count: 0,
						retry_at: None,
						result_count: None,
						truncated: false,
						retrieved_at: None,
						recovery: None,
					},
				}))
			})
		});
	}
	let holders: Vec<Result<Option<Status>>> = holder_group
		.join_all_ordered()
		.await
		.into_iter()
		.map(|item| {
			item.apply_refusal_note();
			item.value
		})
		.collect();
	match holders.into_iter().collect::<Result<Vec<_>>>() {
		Ok(holders) => result.extend(holders.into_iter().flatten()),
		Err(error) if has_requester_grants => tracing::warn!(%error, "holder grant recheck failed"),
		Err(error) => return Err(error),
	}
	if (requester_denied || task_read_denied) && result.is_empty() {
		return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
	}
	Ok(result)
}

async fn holder_may_decline<R: HomeRepository>(
	repository: &R,
	task: Uuid,
	grant: Uuid,
) -> Result<bool> {
	// A non-requester follows the same Task and Run checks as the decline route.
	match with_scope(repository, move |scope| {
		Box::pin(async move {
			let Some(found) = scope.task_grant(task, grant).await? else {
				return Ok(false);
			};
			if found.revoked {
				return Ok(false);
			}
			let identity = scope.identity();
			if found.tenant == identity.tenant && found.root_subject == identity.subject {
				return Ok(false);
			}
			let task = scope.task_read(task).await?;
			let resource = scope.task_resource(&task).await?;
			let Some(binding) = scope.binding(grant).await? else {
				return Ok(false);
			};
			if !Liveness::of(&found, Some(&binding), Some(&task)).live(chrono::Utc::now()) {
				return Ok(false);
			}
			let run = scope.resource("run", binding.admission_id, resource.attributes);
			scope.may(&run, "run.decline_call").await
		})
	})
	.await
	{
		Err(Error::ForbiddenBecause(_)) => Ok(false),
		result => result,
	}
}
/// A check that fails after the target Node has acted. A delegating tool answers it as an unknown
/// outcome (`tools::after_remote_effect`), where pausing would resume into a second admission; the
/// management endpoint keeps `Forbidden`. It is the one `ToolRefused` raised after an effect, so
/// every tool that delegates must pass it through that function.
fn after_effect(by_tool: bool, task: Uuid, what: &str) -> Error {
	if by_tool {
		Error::ToolRefused(
			TaskRefusal::DelegationUnrecorded {
				task: Some(task),
				words: what.into(),
			}
			.refused(),
		)
	} else {
		Error::ForbiddenBecause(ForbiddenReason::WrongScope)
	}
}
/// What the model hears when this Node, not the target, refuses a step after the target admitted.
const UNRECORDED: &str =
	"the target Node admitted the task, but this Node could not record the admission";
/// The error of a step that follows the target Node's admission, as the model should hear it.
/// The management endpoint gets every error unchanged. For the tool, a refusal or a failed
/// request becomes [`after_effect`], since the effect has happened and pausing would resume into
/// a second admission. An ask stays an Authority Pause, as ADR 0109 decided for another Node.
/// Everything else keeps its meaning: a `Conflict` is an internal fault that still fails the Run,
/// and a pending transaction or a database error has its own retry path.
fn refused_after_effect(by_tool: bool, task: Uuid, what: &str, error: Error) -> Error {
	if !by_tool {
		return error;
	}
	match error {
		Error::RemoteExecutionRefused(Refusal::PolicyAsk | Refusal::NodeUseAsk) => error,
		Error::RemoteExecutionRefused(reason) => {
			after_effect(by_tool, task, &format!("{what}: {reason}"))
		}
		Error::ForbiddenBecause(_)
		| Error::Unauthorized
		| Error::NotFound(_)
		| Error::Upstream(_)
		| Error::Internal(_)
		| Error::Unavailable(_) => after_effect(by_tool, task, what),
		error => error,
	}
}
pub async fn activate<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	id: Uuid,
) -> Result<Activation> {
	activate_as(outside, repository, task, id, false).await
}
async fn activate_as<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	id: Uuid,
	by_tool: bool,
) -> Result<Activation> {
	let grant = requester(repository, task, id, true).await?;
	// Admission performs fresh source and receiver checks after the first scope is completed.
	let admission: Admission = repository
		.request(
			outside,
			grant.thread_id,
			&grant.node_id,
			"/scoped/execution/admissions",
			&json!({"grant_id":id}),
		)
		.await
		.map_err(|error| {
			if by_tool
				&& error.flattened_text().as_deref()
					== Some("remote execution authority unavailable")
			{
				Error::ToolRefused(TaskRefusal::AdmissionUnanswered { task }.refused())
			} else {
				error
			}
		})?;
	// From here on the target Node has acted, so the tool hears a refusal of any later step as a
	// partial effect.
	let source = repository
		.node_address(outside, grant.thread_id)
		.await
		.map_err(|error| refused_after_effect(by_tool, task, UNRECORDED, error))?;
	if admission.grant_id != id || admission.source_node != source || admission.task_id != task {
		return Err(after_effect(
			by_tool,
			task,
			"the target Node admitted the task, but its admission did not match this request",
		));
	}
	let admission_id = admission.id;
	with_description(
		outside,
		repository,
		&grant.node_id,
		id,
		move |scope, description| {
			Box::pin(async move {
				scope
					.insert_binding(id, task, &admission, &description)
					.await?;
				let current = scope.binding(id).await?.ok_or_else(|| {
					Error::Conflict("task already has another scoped execution".into())
				})?;
				if !current.matches(admission.id, task, &json!(description.task)) {
					return Err(Error::Conflict("remote execution identity changed".into()));
				}
				Ok(())
			})
		},
	)
	.await
	.map_err(|error| refused_after_effect(by_tool, task, UNRECORDED, error))?;
	let activation: Activation = repository
		.request(
			outside,
			grant.thread_id,
			&grant.node_id,
			&format!("/scoped/execution/admissions/{admission_id}/activate"),
			&json!({"grant_id":id}),
		)
		.await
		.map_err(|error| {
			let what = match &error {
				Error::Upstream(_) | Error::Internal(_) | Error::Unavailable(_) => {
					"the target Node admitted the task, and this Node could not confirm whether it activated it"
				}
				_ => "the target Node admitted the task, but did not activate it",
			};
			refused_after_effect(by_tool, task, what, error)
		})?;
	if activation.run_id != admission_id
		|| activation.admission_id != admission_id
		|| activation.grant_id != id
	{
		return Err(after_effect(
			by_tool,
			task,
			"the target Node activated the task, but its activation did not match this request",
		));
	}
	// Only a matching response says the Run started. An error or an uncertain
	// outcome above leaves the binding unmarked: if the Run did start, its
	// claim moves the Task out of OPEN (#772).
	//
	// The receiver has already started the Run, so a failure to record it must
	// not report the activation as failed: that claim moves the Task out of OPEN
	// anyway, and only a binding without the mark could be read as unstarted.
	let marked = with_scope(repository, move |scope| {
		Box::pin(async move { scope.mark_activated(id).await })
	})
	.await;
	if let Err(error) = marked {
		tracing::warn!(task = %task, grant = %id, %error, "activation was not recorded on the binding");
	}
	Ok(activation)
}
pub async fn activation_binding<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	node: &str,
	grant: Uuid,
) -> Result<Uuid> {
	with_description(outside, repository, node, grant, move |scope, _| {
		Box::pin(async move {
			Ok(scope
				.binding(grant)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?
				.admission_id)
		})
	})
	.await
}
/// Delegate `task` to an Agent on another Node. `by_tool` says whether a Run's tool asks, whose
/// refusals reach the model, or a person through the API, who gets the plain error.
pub async fn delegate<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	node: &str,
	agent: &EntityRef,
	by_tool: bool,
) -> Result<Delegation> {
	delegate_with_model(outside, repository, task, node, agent, by_tool, None).await
}
pub async fn delegate_with_model<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	node: &str,
	agent: &EntityRef,
	by_tool: bool,
	selection: Option<&aidash_domain::TaskModel>,
) -> Result<Delegation> {
	let selection = selection
		.cloned()
		.map(crate::ports::authorization::commands::effects::TaskModelSelection::Explicit);
	delegate_with_selection(
		outside,
		repository,
		task,
		node,
		agent,
		by_tool,
		selection.as_ref(),
	)
	.await
}

pub async fn delegate_with_selection<R: HomeRepository>(
	outside: &mut crate::OutsideTx,
	repository: &R,
	task: Uuid,
	node: &str,
	agent: &EntityRef,
	by_tool: bool,
	selection: Option<&crate::ports::authorization::commands::effects::TaskModelSelection>,
) -> Result<Delegation> {
	use crate::ports::authorization::commands::effects::TaskModelSelection;
	subject(repository)?;
	let inherited = selection.is_some_and(TaskModelSelection::is_inherited);
	let mut id = Uuid::nil();
	for attempt in 0..2 {
		let node_owned = node.to_owned();
		let agent_owned = agent.clone();
		let selection_owned = selection.cloned();
		let (prior, prepare_model) = with_scope(repository, move |scope| {
			Box::pin(async move {
				scope.hold_task(task).await?;
				// For the model, a missing task and one the Run may not see read the same.
				let task = scope.task_read(task).await.map_err(|error| match error {
					Error::ForbiddenBecause(_) if by_tool => {
						super::worker_tasks::task_not_visible()
					}
					error => error,
				})?;
				let resource = scope.task_resource(&task).await?;
				scope.require(&resource, "task.delegate").await?;
				let expected_model = match selection_owned.as_ref() {
					Some(selected) => Some(selected.resolve(task.task_model.as_ref()).clone()),
					None => task.task_model.clone(),
				};
				let prepare_model = match selection_owned {
					Some(TaskModelSelection::Explicit(model)) => Some(model),
					Some(TaskModelSelection::Inherited(model)) => {
						task.task_model.is_none().then_some(model)
					}
					None => None,
				};
				let grants = scope.delegation_grants(&task, &node_owned).await?;
				let prior = grants
					.into_iter()
					.find(|g| {
						g.inspection["agent"]["id"] == agent_owned.id
							&& g.inspection["agent"]["version"] == agent_owned.version
							// Inspection attests the selection even when a fixed-model
							// Agent's binding snapshot does not consume a Task Model.
							&& expected_model
								.as_ref()
								.is_none_or(|m| g.inspection["task_model"] == json!(m))
					})
					.map(|g| g.id);
				Ok((prior, prepare_model))
			})
		})
		.await?;
		id = prior.unwrap_or_else(Uuid::new_v4);
		if prior.is_some() {
			break;
		}
		let input = PrepareInput {
			task_model: prepare_model,
			id,
			node_id: node.into(),
			agent: agent.clone(),
			ttl_seconds: 3600,
			semantic: Request::Disabled {},
		};
		let prepared = if inherited {
			repository.prepare_inherited(outside, task, input).await
		} else {
			repository.prepare(outside, task, input).await
		};
		match prepared {
			Ok(_) => break,
			Err(Error::Conflict(ref message))
				if inherited
					&& attempt == 0 && message == "task changed during grant preparation" =>
			{
				continue;
			}
			Err(error) => return Err(error),
		}
	}
	activate_as(outside, repository, task, id, by_tool).await?;
	Ok(Delegation {
		task_id: task,
		node_id: node.into(),
		agent_id: agent.id.clone(),
		agent_version: agent.version.clone(),
	})
}
pub async fn follow_up<R: HomeRepository>(
	repository: &R,
	task: Uuid,
	id: Uuid,
	input: FollowUpInput,
) -> Result<Task> {
	nonempty(&input.title, "follow-up title")?;
	nonempty(&input.description, "follow-up description")?;
	let grant = requester(repository, task, id, false).await?;
	let identity = subject(repository)?;
	let grant_id = grant.id;
	let by = identity.subject;
	with_scope(repository, move |scope| {
		Box::pin(async move {
			let prior = managed_task(scope, task, false).await?;
			let thread = scope.thread(prior.thread_id).await?;
			scope.require(&thread, "task.create").await?;
			let binding = scope
				.binding(id)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			let run = scope.resource("run", binding.admission_id, thread.attributes);
			scope.require(&run, "run.control").await?;
			let key = format!("remote-follow-up:{}:{}", grant_id, input.id);
			// Independent intent avoids importing invalid producer context through parent or dependency links.
			let input = NewTask {
				task_model: None,
				title: input.title,
				description: input.description,
				goal: None,
				requirements: serde_json::to_value(input.requirements)?,
				dependencies: vec![],
				parent_id: None,
			};
			scope.create_task(prior.thread_id, &input, &by, &key).await
		})
	})
	.await
}
pub async fn provenance<R: HomeRepository>(
	repository: &R,
	task: Uuid,
	id: Uuid,
) -> Result<Option<Provenance>> {
	requester(repository, task, id, true).await?;
	subject(repository)?;
	with_scope(repository, move |scope| {
		Box::pin(async move {
			if !scope.grant_output_visible(id).await? {
				return Err(Error::ForbiddenBecause(ForbiddenReason::NotVisible));
			}
			let receipt = scope.receipt(id).await?;
			scope.provenance(receipt).await
		})
	})
	.await
}
#[cfg(test)]
mod tests;

pub async fn answer_human<R: HomeRepository>(
	repository: &R,
	task: Uuid,
	grant: Uuid,
	id: Uuid,
	response: serde_json::Value,
) -> Result<aidash_domain::HumanRequest> {
	subject(repository)?;
	with_scope(repository, move |scope| {
		Box::pin(async move {
			let read = managed_task(scope, task, true).await?;
			let current = scope
				.requester_grant(task, grant)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			let bound = scope
				.binding_for_update(grant)
				.await?
				.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotVisible))?;
			// A Run asleep on this question keeps its grant while its Task is open
			// (#1013), however long the person takes to answer.
			if !Liveness::of(&current, Some(&bound), Some(&read)).live(chrono::Utc::now()) {
				// Preserve the revoked-grant boundary except for a known closed
				// question; answer_human still checks the person's answer authority.
				let closed = scope
					.human_requests(grant, bound.admission_id)
					.await?
					.into_iter()
					.any(|request| {
						request.id == id
							&& request.answered_by.as_deref() == Some("system")
							&& request
								.response
								.as_ref()
								.and_then(|value| value.get("reason"))
								.and_then(serde_json::Value::as_str)
								== Some("run_ended")
					});
				if !closed {
					return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
				}
			}
			scope
				.answer_human(grant, bound.admission_id, id, response)
				.await
		})
	})
	.await
}
