//! HTTP commands adapt the shared application use case and commit its source authority lease.
use super::*;
use crate::apps::{
	identity::repositories::remote_commands::connections,
	workspaces::repositories::attachment_bytes::AttachmentBytes,
};
use aidash_application::authorization::commands::effects;
use aidash_application::federation::inbound::Admitted;
use aidash_application::ports::authorization::commands::effects::RemoteCommandEffects as _;
// Only the opt-in integration-test feature compiles this per-child, one-shot
// barrier. No request input or production configuration can arm it.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod onward_model_regression {
	use std::{
		collections::HashMap,
		sync::{LazyLock, Mutex},
	};
	use tokio::sync::oneshot;
	use uuid::Uuid;

	type Gate = (oneshot::Sender<()>, oneshot::Receiver<()>);
	static GATES: LazyLock<Mutex<HashMap<Uuid, Gate>>> =
		LazyLock::new(|| Mutex::new(HashMap::new()));

	pub fn arm(child: Uuid) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
		let (entered, observed) = oneshot::channel();
		let (resume, released) = oneshot::channel();
		assert!(
			GATES
				.lock()
				.unwrap()
				.insert(child, (entered, released))
				.is_none()
		);
		(observed, resume)
	}

	pub(super) async fn pause(child: Uuid) {
		let gate = GATES.lock().unwrap().remove(&child);
		if let Some((entered, released)) = gate {
			let _ = entered.send(());
			let _ = released.await;
		}
	}
}

pub(crate) async fn handle(f: Federation, admitted: Admitted, input: Input) -> Result<Value> {
	use crate::apps::execution::models::subnode_journal::batch;
	if matches!(
		input.operation.as_str(),
		"transition"
			| "run_message_terminal_transition"
			| "run_message_complete"
			| "queue_delivery_decide"
	) {
		batch::retry!(handle_once(&f, &admitted, &input, true)).await
	} else {
		handle_once(&f, &admitted, &input, false).await
	}
}

async fn handle_once(
	f: &Federation,
	admitted: &Admitted,
	input: &Input,
	journal: bool,
) -> Result<Value> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		use crate::apps::execution::models::subnode_journal::batch;

		if input.operation == "run_message_cancelled_attempt" {
			let attempt = serde_json::from_value(input.data["attempt_id"].clone())?;
			return Ok(serde_json::Value::Bool(
				crate::apps::identity::repositories::remote_commands::cancelled_attempt(
					outside,
					f,
					admitted,
					input.grant_id,
					input.admission_id,
					attempt,
				)
				.await?,
			));
		}

		let node = &admitted.sender.to_string();
		let (mut access, description) =
			match crate::database::native::Open::lending(outside, async |outside| {
				super::super::description_lease_mode(outside, f, node, input.grant_id, true).await
			})
			.await
			{
				Ok(lease) => lease.split(),
				Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::CrossNodeGrantRevoked,
				)) if aidash_domain::identity::commands::is_terminal_ending(
					&input.operation,
					&input.data,
				) =>
				{
					return reconcile_terminal_replay(outside, f, node, input).await;
				}
				Err(error) => return Err(error),
			};
		let supplied = (
			input.causing_event,
			input.dedup_key.as_deref(),
			input.trace_id,
		);
		if supplied != (None, None, None)
			&& !description.node_handoff.as_ref().is_some_and(|route| {
				supplied
					== (
						route.causing_event,
						route.dedup_key.as_deref(),
						route.trace_id,
					)
			}) {
			return access
				.finish(Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				)))
				.await;
		}
		if journal {
			batch::begin(&mut **access.tx).await?;
		}
		access.worker();
		access.read_grant = Some(input.grant_id);
		let agent = &description.inspection.agent;
		// The Request this Home asks of the sender now, with the grant's Run-only answers: the
		// Description was rebuilt for this command, so a change to either reaches it at once.
		let request = match aidash_application::authorization::peer::tool_request::requested_tools(
			&description,
		) {
			Ok(request) => request,
			Err(error) => return access.finish(Err(error.into())).await,
		};
		if matches!(
			input.operation.as_str(),
			super::queue_deliveries::READ_OPERATION
				| super::queue_deliveries::ASK_OPERATION
				| super::queue_deliveries::DECIDE_OPERATION
		) {
			let result = super::queue_deliveries::handle(
				&mut access,
				f,
				admitted,
				&description,
				request.as_ref(),
				input,
			)
			.await;
			if let Err(error) = &result {
				tracing::warn!(
					operation = %input.operation,
					error = %error,
					"scoped home delivery command rejected"
				);
			}
			let result = if journal {
				batch::finish(&mut **access.tx, result).await
			} else {
				result
			};
			return access.finish(result).await;
		}
		// Resolve only the exact record named in the verified Node handoff. The
		// receiver's current Peer Mapping must also be allowed to see the source.
		let pin = if matches!(
			input.operation.as_str(),
			"thread_record" | "thread_record_chunk"
		) && let Some(handoff) = &description.node_handoff
			&& let Some(kind) = input.data["kind"].as_str()
			&& let Ok(id) = serde_json::from_value::<Uuid>(input.data["id"].clone())
			&& let Some(pin) = handoff.input_record(kind, id)
		{
			let check = async {
				let binding = super::binding(&mut access, input.grant_id).await?.ok_or(
					crate::Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
				)?;
				if binding.admission_id != input.admission_id
					|| binding.task_id != description.task.id
				{
					return Err(crate::Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::WrongScope,
					));
				}
				require_mapped_record(&mut access, f, admitted, pin.thread, kind, id).await
			}
			.await;
			if let Err(error) = check {
				return access.finish(Err(error)).await;
			}
			Some(pin)
		} else {
			None
		};
		let mut command_scope = crate::bootstrap::remote_command_scope(f, &mut access);
		command_scope.confirmed_input = pin;
		command_scope.bindings = Some(&description.inspection.binding_snapshot);
		let command = aidash_application::authorization::commands::Command {
			grant_id: input.grant_id,
			admission_id: input.admission_id,
			operation: &input.operation,
			data: &input.data,
			node,
			agent: &agent.id,
			version: &agent.version,
			request: request.as_ref(),
		};
		if input.operation == "thread_search" {
			enum External {
				Replay(Value),
				Search { thread: Uuid, query: Value },
			}
			let only_fields = |data: &Value, allowed: &[&str]| -> Result<()> {
				let Some(object) = data.as_object() else {
					return Err(crate::Error::Invalid(
						"request data must be an object".into(),
					));
				};
				if let Some(unknown) = object.keys().find(|key| !allowed.contains(&key.as_str())) {
					return Err(crate::Error::Invalid(format!(
						"unknown request field: {unknown}"
					)));
				}
				Ok(())
			};
			let next = match aidash_application::authorization::commands::prepare(
				&mut command_scope,
				command,
			)
			.await
			.map_err(crate::Error::from)
			{
				Ok(aidash_application::authorization::commands::Admission::Replay(result)) => {
					Ok(External::Replay(result))
				}
				Ok(aidash_application::authorization::commands::Admission::Ready(prepared)) => {
					let task = prepared.task;
					async {
						only_fields(&input.data, &["run_id", "input"])?;
						let resource = command_scope.thread(task.thread_id).await?;
						command_scope.require(&resource, "thread.read").await?;
						if input.data["input"]
							.get("image")
							.is_some_and(|image| !image.is_null())
						{
							return Err(crate::Error::Invalid(
								"a Run executing for another Home searches this Thread by text only"
									.into(),
							));
						}
						Ok(External::Search {
							thread: task.thread_id,
							query: input.data["input"].clone(),
						})
					}
					.await
				}
				Err(error) => Err(error),
			};
			let next = match next {
				Ok(next) => next,
				Err(error) => return access.finish(Err(error)).await,
			};
			if let External::Replay(result) = next {
				return access.finish(Ok(result)).await;
			}
			access.lists = true;
			access.durable_audit = true;
			let saved = crate::semantic::native_memory::SavedLease::from_access(access).await?;
			let store = f.store.clone();
			let grant_id = input.grant_id;
			return async {
				let value = match next {
					External::Replay(_) => unreachable!(),
					External::Search { thread, query } => Box::pin(
						crate::apps::identity::repositories::remote_commands::search::thread_search(
							outside, &saved, &store, thread, &query,
						),
					)
					.await?,
				};
				saved
					.scoped_boxed(outside, &store, Uuid::nil(), move |lease, _| {
						Box::pin(async move {
							let access = lease.access().ok_or_else(|| {
								crate::Error::Internal("the saved lease holds no authority".into())
							})?;
							if crate::authorization::remote::live(access, grant_id).await? {
								Ok(value)
							} else {
								Err(crate::Error::ForbiddenBecause(
									aidash_domain::ForbiddenReason::AuthorityChanged,
								))
							}
						})
					})
					.await
			}
			.await;
		}
		if effects::is_connection(&input.operation) {
			let step = effects::connection(&mut command_scope, command)
				.await
				.map_err(crate::Error::from);
			let work = match step {
				Ok(effects::ConnectionStep::Call(work)) => work,
				Ok(effects::ConnectionStep::Answer(result)) => {
					return access.finish(Ok(result)).await;
				}
				Err(error) => {
					tracing::warn!(operation=%input.operation,error=%error,"scoped home command rejected");
					return access.finish(Err(error)).await;
				}
			};
			// The call leaves this process, so it holds no lease (ADR 0234).
			// Recheck live grant, Run, target, and owner authority before
			// journaling and again immediately before dispatch.
			struct ConnectionDispatchFence<'a> {
				f: &'a Federation,
				saved: &'a crate::semantic::native_memory::SavedLease,
				bindings: &'a aidash_domain::registry::bindings::BindingSnapshot,
				command: aidash_application::authorization::commands::Command<'a>,
				owner: &'a aidash_application::oauth_connections::Owner,
			}
			#[async_trait::async_trait]
			impl connections::DispatchFence for ConnectionDispatchFence<'_> {
				async fn recheck(
					&self,
					outside: &mut aidash_application::OutsideTx,
				) -> aidash_application::Result<()> {
					let f = self.f;
					let bindings = self.bindings;
					let command = self.command;
					let owner = self.owner;
					self.saved
						.scoped_boxed(outside, &f.store, Uuid::nil(), move |lease, _| {
							Box::pin(async move {
								let access = lease.access().ok_or_else(|| {
									crate::Error::Internal(
										"the saved lease holds no authority".into(),
									)
								})?;
								let mut scope = crate::bootstrap::remote_command_scope(f, access);
								scope.bindings = Some(bindings);
								effects::recheck_connection(&mut scope, command, owner)
									.await
									.map_err(Into::into)
							})
						})
						.await
						.map_err(Into::into)
				}
			}
			let saved = crate::semantic::native_memory::SavedLease::from_access(access).await?;
			let bindings = &description.inspection.binding_snapshot;
			let fence = ConnectionDispatchFence {
				f,
				saved: &saved,
				bindings,
				command,
				owner: &work.owner,
			};
			let result = connections::execute(
				outside,
				&f.store,
				bindings,
				input.grant_id,
				input.admission_id,
				&work,
				&fence,
			)
			.await?;
			return saved
				.scoped_boxed(outside, &f.store, Uuid::nil(), move |lease, _| {
					Box::pin(async move {
						let access = lease.access().ok_or_else(|| {
							crate::Error::Internal("the saved lease holds no authority".into())
						})?;
						let mut scope = crate::bootstrap::remote_command_scope(f, access);
						scope.bindings = Some(bindings);
						effects::settle_connection(&mut scope, command, result)
							.await
							.map_err(Into::into)
					})
				})
				.await;
		}
		if effects::is_onward(command_scope.local_node(), &input.operation, &input.data) {
			// Multi-hop delegation (#654): check the child under this lease, release
			// it, and only then prepare and activate this Home's own grant, which
			// talks to the target Node. A repeat of a command already handed on
			// answers what it answered then.
			enum Next {
				Replay(Value),
				HandOn(effects::Onward, Vec<String>),
			}
			let next = match effects::onward(&mut command_scope, command)
				.await
				.map_err(crate::Error::from)
			{
				Ok(effects::OnwardStep::Replay(result)) => Ok(Next::Replay(result)),
				Ok(effects::OnwardStep::HandOn(onward)) => {
					crate::apps::identity::repositories::remote_grants::persistence::subject_chain(
						&mut access,
						input.grant_id,
					)
					.await
					.map(|chain| Next::HandOn(onward, chain))
				}
				Err(error) => Err(error),
			};
			let identity = access.identity.clone();
			return match access.finish(next).await? {
				Next::Replay(result) => Ok(result),
				Next::HandOn(onward, chain) => {
					#[cfg(feature = "test-support")]
					onward_model_regression::pause(onward.child).await;
					let root = identity.subject.clone();
					let home = HandOnHome {
						federation: f.clone(),
						identity,
					};
					let grant_id = input.grant_id;
					let output =
						crate::database::provider_io::try_isolated_root_scoped(move |outside| {
							Box::pin(async move {
								effects::hand_on(&home, outside, &root, grant_id, chain, onward)
									.await
							})
						})
						.await
						.map_err(|_| crate::Error::Conflict("node is draining".into()))?;
					output.apply_refusal_note();
					output.value.map_err(Into::into)
				}
			};
		}
		let result = effects::execute(&mut command_scope, command, agent)
			.await
			.map_err(Into::into);
		let tenant = access.identity.tenant.clone();
		if let Err(error) = &result {
			tracing::warn!(operation=%input.operation,error=%error,"scoped home command rejected");
		}
		let result = if journal {
			batch::finish(&mut **access.tx, result).await
		} else {
			result
		};
		let outcome = access.finish(result).await;
		// Persist the Home-side Completion Review outside the rolled-back
		// Effect::Complete transaction so a person can approve it and the remote
		// Node's retry succeeds once approved without caching a false receipt.
		if input.operation == "run_message_complete"
			&& matches!(
				&outcome,
				Err(crate::Error::Conflict(msg))
					if msg == "Completion Review required at Home before completing remote Root Task"
			) && let (Ok(completion), Some(key)) = (
			serde_json::from_value::<aidash_domain::deliverable::Completion>(
				input.data["completion"].clone(),
			),
			input.data["key"].as_str(),
		) {
			let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant)?;
			let admission = input.admission_id;
			let key = key.to_owned();
			let review_id = f
				.store
				.control_pool
				.atomic_with(outside, &scope, async |tx| {
					use reinhardt::db::orm::Model;
					let task_id: Uuid =
						crate::apps::execution::models::RunInput::read_run(tx, admission)
							.await?
							.task_id;
					let thread_id: Option<Uuid> = crate::apps::workspaces::models::Task::objects()
						.filter(crate::apps::workspaces::models::Task::field_id().eq(task_id))
						.all_with_executor(tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)?
						.pop()
						.map(|t| t.thread_id);
					let Some(thread_id) = thread_id else {
						return Ok(None);
					};
					let Some(thread) = crate::apps::workspaces::models::Thread::objects()
						.filter(crate::apps::workspaces::models::Thread::field_id().eq(thread_id))
						.all_with_executor(tx)
						.await
						.map_err(reinhardt::core::exception::Error::from)?
						.pop()
					else {
						return Ok(None);
					};
					let domain_thread: aidash_domain::Thread = thread.into();
					let id = crate::apps::execution::repositories::completion_reviews::open_remote(
						tx,
						&tenant,
						admission,
						task_id,
						&domain_thread,
						&completion,
						&key,
					)
					.await?;
					Ok(Some(id))
				})
				.await?;
			if let Some(id) = review_id {
				return Err(crate::Error::Conflict(format!(
					"Completion Review required at Home before completing remote Root Task (review_id={id})"
				)));
			}
		}
		outcome
	}))
	.await
}

async fn reconcile_terminal_replay(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	node: &str,
	input: &Input,
) -> Result<Value> {
	let (mut access, handoff) =
		super::super::terminal_replay_lease(outside, f, node, input.grant_id, input.admission_id)
			.await?;
	let result = async {
		let supplied = (
			input.causing_event,
			input.dedup_key.as_deref(),
			input.trace_id,
		);
		if supplied != (None, None, None)
			&& !handoff.as_ref().is_some_and(|route| {
				supplied
					== (
						route.causing_event,
						route.dedup_key.as_deref(),
						route.trace_id,
					)
			}) {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		if let Some(run) = input.data.get("run_id")
			&& *run != serde_json::json!(input.admission_id)
		{
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		let metadata = aidash_domain::identity::commands::prepare(&input.operation, &input.data)?;
		let Some((saved_digest, saved_result)) =
			crate::apps::identity::repositories::remote_commands::previous_replay(
				&mut access,
				input.grant_id,
				&metadata.request_key,
			)
			.await?
		else {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::CrossNodeGrantRevoked,
			));
		};
		if saved_digest != metadata.digest {
			return Err(crate::Error::Conflict(
				"remote command key binds different input".into(),
			));
		}
		Ok(saved_result)
	}
	.await;
	access.finish(result).await
}

async fn require_mapped_record(
	lease: &mut crate::authorization::access::Access,
	f: &Federation,
	admitted: &Admitted,
	thread: Uuid,
	kind: &str,
	id: Uuid,
) -> Result<()> {
	crate::authorization::peer::with_access_under_lease(
		lease,
		f,
		admitted,
		async |_lease, mapped| mapped.thread_record(thread, kind, id).await.map(|_| ()),
	)
	.await
}

/// The Home's side of handing an onward delegation on (#654, ADR 0109), as
/// the grant's root person acting for its whole chain. Each step is a short
/// transaction of its own, so none spans the peer calls of preparing and
/// activating the next grant.
struct HandOnHome {
	federation: Federation,
	identity: crate::authorization::identity::SubjectIdentity,
}

/// One check of [`HandOnHome`]: the asking grant's liveness and the chain's
/// authority, in one transaction under the chain's subjects.
struct HandOnAccess<'a>(&'a mut crate::authorization::access::Access);

impl effects::HandOnRepository for HandOnHome {
	fn with_scope<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		chain: &'o [String],
		work: Box<
			dyn for<'s> FnOnce(
					&'s mut dyn effects::HandOnScope,
					aidash_application::outside_tx::Within<'s, 'o>,
				) -> futures_util::future::BoxFuture<
					's,
					aidash_application::Result<()>,
				> + Send
				+ 'o,
		>,
	) -> futures_util::future::BoxFuture<'o, aidash_application::Result<()>> {
		let store = &self.federation.store;
		let identity = &self.identity;
		let chain = chain.to_vec();
		let fut = crate::authorization::access::Access::scoped_boxed_mode(
			outside,
			store,
			identity,
			false,
			move |access, _within| {
				Box::pin(async move {
					access.subjects = chain;
					let mut scope = HandOnAccess(access);
					work(&mut scope, std::marker::PhantomData)
						.await
						.map_err(crate::Error::from)
				})
			},
		);
		Box::pin(async move { fut.await.map_err(Into::into) })
	}

	fn delegate<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		chain: Vec<String>,
		onward: &'o effects::Onward,
	) -> futures_util::future::BoxFuture<
		'o,
		aidash_application::Result<aidash_domain::federation::Delegation>,
	> {
		Box::pin(async move {
			let repository = crate::apps::identity::repositories::home_execution::Repository {
				runtime: self.federation.clone(),
				actor: Some(crate::authorization::identity::Actor::Subject(
					self.identity.clone(),
				)),
				worker: None,
				chain: Some(chain),
			};
			aidash_application::authorization::home::delegate_with_selection(
				outside,
				&repository,
				onward.child,
				&onward.node,
				&onward.agent,
				true,
				onward.task_model.as_ref(),
			)
			.await
		})
	}

	fn save_replay<'o>(
		&'o self,
		outside: &'o mut aidash_application::OutsideTx,
		grant: Uuid,
		replay: &'o effects::OnwardReplay,
		result: &'o Value,
	) -> futures_util::future::BoxFuture<'o, aidash_application::Result<()>> {
		let store = &self.federation.store;
		let identity = &self.identity;
		let fut = crate::authorization::access::Access::scoped_boxed_mode(
			outside,
			store,
			identity,
			false,
			move |access, _within| {
				Box::pin(async move {
					crate::apps::identity::repositories::remote_grants::persistence::save_onward_replay(
						access,
						grant,
						(&replay.request_key, &replay.digest),
						result,
					)
					.await
				})
			},
		);
		Box::pin(async move { fut.await.map_err(Into::into) })
	}
}

#[async_trait::async_trait]
impl effects::HandOnScope for HandOnAccess<'_> {
	async fn live(&mut self, grant: Uuid) -> aidash_application::Result<bool> {
		crate::apps::identity::repositories::remote_grants::persistence::live(self.0, grant)
			.await
			.map_err(Into::into)
	}

	async fn task_read(&mut self, id: Uuid) -> aidash_application::Result<aidash_domain::Task> {
		self.0.task_read(id).await.map_err(Into::into)
	}

	async fn task_resource(
		&mut self,
		task: &aidash_domain::Task,
	) -> aidash_application::Result<aidash_domain::policy::Resource> {
		self.0.task_resource(task).await.map_err(Into::into)
	}

	fn node_resource(&self, node: &str) -> aidash_domain::policy::Resource {
		self.0
			.resource("node", node, serde_json::json!({"remote_node": node}))
	}

	async fn require(
		&mut self,
		resource: &aidash_domain::policy::Resource,
		action: &str,
	) -> aidash_application::Result<()> {
		self.0.require(resource, action).await.map_err(Into::into)
	}
}

/// The bytes of one part of a remote attachment fetch. Base64 makes a part a
/// third larger, and the caller reads an answer of at most 12 MiB, so 4 MiB
/// leaves room for the rest of the answer.
const ATTACHMENT_PART_BYTES: u64 = 4 * 1024 * 1024;

/// Fetch only for the direct delegate, under both the live grant and the
/// caller's current Peer Mapping. Bytes are never persisted on the receiver.
/// They are read between two checks of that authority, with no transaction
/// open, so a grant revoked during the read discloses nothing.
pub(crate) async fn thread_attachment(
	f: Federation,
	admitted: Admitted,
	input: AttachmentInput,
) -> Result<AttachmentResponse> {
	use base64::Engine as _;
	let allowed = allow_attachment(&f, &admitted, &input).await?;
	let size = u64::try_from(allowed.attachment.size_bytes)
		.map_err(|_| crate::Error::Conflict("OBJECT_INTEGRITY".into()))?;
	if input.offset > size {
		return Err(crate::Error::Invalid("INVALID_READ_RANGE".into()));
	}
	let end = input.offset.saturating_add(ATTACHMENT_PART_BYTES).min(size);
	let mut part = allowed.bytes;
	let (store, range) = (f.store.clone(), input.offset..end);
	let bytes = crate::database::provider_io::blob_io(move |outside| {
		Box::pin(async move { part.range(&store, outside, range).await })
	})
	.await?;
	let current = allow_attachment(&f, &admitted, &input).await?;
	let attachment = current.attachment;
	if attachment.sha256 != allowed.attachment.sha256
		|| attachment.size_bytes != allowed.attachment.size_bytes
	{
		return Err(crate::Error::Conflict(
			"attachment integrity check failed".into(),
		));
	}
	let metadata = attachment.metadata();
	Ok(AttachmentResponse {
		filename: metadata.filename,
		media_type: metadata.media_type,
		size_bytes: attachment.size_bytes,
		message_id: current.message,
		sha256: attachment.sha256,
		offset: input.offset,
		content_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
		next_offset: (end < size).then_some(end),
	})
}

/// An attachment a remote grant may read now.
struct AllowedAttachment {
	attachment: aidash_domain::threads::channels::AttachmentState,
	message: Uuid,
	bytes: AttachmentBytes,
}

async fn allow_attachment(
	f: &Federation,
	admitted: &Admitted,
	input: &AttachmentInput,
) -> Result<AllowedAttachment> {
	crate::database::run_owner(crate::database::run_root(async |outside| {
		if admitted.subject().is_none() {
			return Err(crate::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		}
		let (mut access, description) =
			crate::database::native::Open::lending(outside, async |outside| {
				super::super::description_lease_mode(
					outside,
					f,
					&admitted.sender.to_string(),
					input.grant_id,
					false,
				)
				.await
			})
			.await?
			.split();
		access.worker();
		access.read_grant = Some(input.grant_id);
		let pin = description
			.node_handoff
			.as_ref()
			.and_then(|handoff| handoff.input_record("attachment", input.attachment_id));
		let thread = pin.map_or(description.task.thread_id, |result| result.thread);
		let mut lease = crate::collaboration::access::Lease::from_borrowed(&mut access);
		let result: Result<AllowedAttachment> = async {
			let binding = super::binding(lease.access_mut(), input.grant_id)
				.await?
				.ok_or(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::NotVisible,
				))?;
			if binding.admission_id != input.admission_id || binding.task_id != description.task.id
			{
				return Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::WrongScope,
				));
			}
			require_mapped_record(
				lease.access_mut(),
				f,
				admitted,
				thread,
				"attachment",
				input.attachment_id,
			)
			.await?;
			let record = lease
				.access_mut()
				.thread_record(thread, "attachment", input.attachment_id)
				.await?;
			if let Some(result) = pin {
				result.check_attachment(input.attachment_id, &record)?;
			}
			// Attachment reads must remain visible to grant provenance after the lease closes.
			{
				use aidash_application::ports::authorization::journals::{
					ReadJournalScope as _, ReadMembership,
				};
				let mut journal = crate::bootstrap::run_visibility_scope(lease.access_mut());
				match journal.membership() {
					(None, Some(grant)) => {
						journal
							.record_sources(
								ReadMembership::RemoteGrant(grant),
								thread,
								&[("attachment".into(), input.attachment_id)],
							)
							.await?
					}
					_ => {
						return Err(crate::Error::ForbiddenBecause(
							aidash_domain::ForbiddenReason::NotVisible,
						));
					}
				}
			}
			let (attachment, _) = aidash_application::threads::channels::authorize_download(
				&mut crate::bootstrap::channel_scope(&f.store, &mut lease),
				thread,
				input.attachment_id,
			)
			.await?;
			// The visible record names the attachment the grant may read; its size
			// comes from the attachment row the bytes belong to.
			if record["sha256"] != attachment.sha256 {
				return Err(crate::Error::Conflict(
					"attachment integrity check failed".into(),
				));
			}
			if !super::super::live(lease.access_mut(), input.grant_id).await? {
				return Err(crate::Error::ForbiddenBecause(
					aidash_domain::ForbiddenReason::AuthorityChanged,
				));
			}
			Ok(AllowedAttachment {
				bytes: AttachmentBytes::of(&lease.access_mut().identity.tenant, &attachment)?,
				message: serde_json::from_value(record["message_id"].clone())?,
				attachment,
			})
		}
		.await;
		access.finish(result).await
	}))
	.await
}
#[derive(Clone)]
pub struct RemoteCommands {
	pub(crate) runtime: Federation,
}
#[reinhardt::injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> RemoteCommands {
	RemoteCommands { runtime }
}
pub(crate) use super::deliveries::{
	chunk as delivery_chunk, commit as delivery_commit, prepare as delivery_prepare,
};
pub(crate) use crate::apps::identity::serializers::remote_execution_commands::AttachmentInput;
pub(crate) use crate::apps::identity::serializers::remote_execution_commands::AttachmentResponse;
pub(crate) use crate::apps::identity::serializers::remote_execution_commands::Input;
pub(crate) use crate::apps::identity::serializers::remote_execution_commands::{
	DeliveryChunk, DeliveryOpen,
};
