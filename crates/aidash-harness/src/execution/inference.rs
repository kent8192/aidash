//! Write each call down before dispatch. Settle under the original attempt even when a
//! different generation owns the Run by the time the response arrives.
//!
//! A model call changes no file, and [`Worker::work`] has saved the Scratch Space through the last step
//! before it. So the Run can be let go of here to wait without another copy.
use super::*;
use crate::{agent::RETRIES, dispatch};
use aidash_application::model_calls::{self, PlanRetry};
use aidash_domain::{
	RunKind, TaskRun, budgets::ReservationState, ids::AttemptId, provider::usage::UsageOutcome,
};
use uuid::Uuid;

enum InferStep {
	Done(Action),
	Retry,
	Hold,
}

const MAX_REQUEST_IMAGES: usize = 8;
const MAX_REQUEST_IMAGE_BYTES: u64 = 20 * 1024 * 1024;

impl<R: WorkspaceRepository + 'static> Worker<R> {
	async fn resolve_request_media(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		anchors: &[aidash_domain::media::AnchoredMedia],
	) -> Result<
		std::collections::BTreeMap<
			aidash_domain::media::MediaKey,
			aidash_domain::provider::ContentPart,
		>,
	> {
		let mut resolved = std::collections::BTreeMap::new();
		if anchors.is_empty() {
			return Ok(resolved);
		}
		let mut count = 0usize;
		let mut used_bytes = 0u64;
		for anchor in anchors.iter().rev() {
			if count >= MAX_REQUEST_IMAGES {
				break;
			}
			let candidate = match self.cached_media(auth.run_id, anchor.key) {
				Some(part) => Some(part),
				None => {
					let fetched = self
						.runtime
						.resolve_media(outside, auth, &anchor.reference)
						.await?;
					if let Some(ref part) = fetched {
						self.cache_media(auth.run_id, anchor.key, part.clone());
					}
					fetched
				}
			};
			match candidate {
				Some(part) => {
					let size = part.payload_bytes();
					if used_bytes.saturating_add(size) > MAX_REQUEST_IMAGE_BYTES {
						continue;
					}
					used_bytes = used_bytes.saturating_add(size);
					count += 1;
					resolved.insert(anchor.key, part);
				}
				None => {
					resolved.insert(
						anchor.key,
						anchor
							.reference
							.omission(aidash_domain::media::MediaOmission::Unavailable),
					);
				}
			}
		}
		Ok(resolved)
	}

	async fn interrupt_inference(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		id: AttemptId,
		signalled: bool,
	) -> Result<bool> {
		if !signalled {
			let pending = self
				.repository
				.read_task(
					outside,
					auth.workspace_id,
					auth.task_id,
					move |state, now| {
						if state.admit(auth, now).is_err() {
							return Ok(false);
						}
						Ok(state.next_urgent(auth, now)?.is_some())
					},
				)
				.await?;
			if !pending {
				return Ok(false);
			}
		}
		self.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					if state.admit(auth, now).is_err() {
						return Ok(false);
					}
					let Some(urgent) = state.next_urgent(auth, now)? else {
						return Ok(false);
					};
					if !crate::activity::interrupt(state, auth, urgent, now)? {
						return Ok(false);
					}
					dispatch::settle(state, id, UsageOutcome::Unknown, now)?;
					Progress::retry(state, auth, id)?;
					Ok(true)
				},
			)
			.await
	}

	/// Returns `(action, pod_left)` where `pod_left` is `true` when `hold()` already suspended,
	/// checkpointed, committed the wait + pod leave, and notified `ExecutionPods::leave`.
	pub(super) async fn infer(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		run: TaskRun,
		news: &mut watch::Receiver<u64>,
		pre_save: PreSave,
	) -> Result<(Action, bool)> {
		let mut retry = PlanRetry::default();
		let mut refusals = 0;
		loop {
			let id: AttemptId = Uuid::new_v4().into();
			let binding = match self.runtime.bind(outside, &run, id).await {
				Ok(binding) => binding,
				Err(error) => {
					self.hold(outside, auth, error, None, pre_save).await?;
					return Ok((Action::Released, true));
				}
			};
			if let Err(error) = binding.provider.admit(outside, &mut retry).await {
				// Learning can always wait, whatever keeps the provider from answering.
				let retry = (run.role_kind == RunKind::Dreaming).then_some(RETRY);
				self.hold(outside, auth, error, retry, pre_save).await?;
				return Ok((Action::Released, true));
			}
			let anchors = self
				.repository
				.read_task(outside, auth.workspace_id, auth.task_id, move |state, _| {
					Progress::pending_media_anchors(state, auth)
				})
				.await?;
			let resolved_media = self.resolve_request_media(outside, auth, &anchors).await?;
			let request = self
				.repository
				.transact_task(outside, auth.workspace_id, auth.task_id, |state, now| {
					if run.role_kind == RunKind::Dreaming || Progress::has_lookups(state, auth)? {
						return Ok(None);
					}
					Progress::prepare_with_media(state, auth, &binding, id, &resolved_media, now)
						.map(Some)
				})
				.await;
			let request = match request {
				Ok(None) => {
					self.repository
						.transact(outside, auth.workspace_id, |state, now| {
							Progress::prepare_with_media(
								state,
								auth,
								&binding,
								id,
								&resolved_media,
								now,
							)
						})
						.await
				}
				Ok(Some(request)) => Ok(request),
				Err(error) => Err(error),
			};
			let request = match request {
				Err(error) if dispatch::is_out_of_calls(&error) => {
					self.repository
						.transact_task(
							outside,
							auth.workspace_id,
							auth.task_id,
							move |state, now| state.leave(auth, Leave::Failed, now),
						)
						.await?;
					return Ok((Action::Released, false));
				}
				Err(error) => {
					// The Model may have been turned off since the binding was read.
					self.hold(outside, auth, error, None, pre_save).await?;
					return Ok((Action::Released, true));
				}
				Ok(request) => request,
			};

			let (cancel, cancelled) = tokio::sync::oneshot::channel();
			let mut inference = spawn_isolated_root(outside, move |child| {
				Box::pin(async move {
					let response = tokio::select! {
						biased;
						response = binding.provider.infer_attempt(child, request, binding.progress.as_ref(), &mut retry) => Some(response),
						_ = cancelled => None,
					};
					(response, retry)
				})
			});
			let result = loop {
				tokio::select! {
					biased;
					finished = inference.wait() => break Some(finished.value),
					signalled = wait_for_news(news), if run.role_kind == RunKind::Participant => {
						if self.interrupt_inference(outside, auth, id, signalled).await? {
							let _ = cancel.send(());
							if let (Some(late), _) = inference.join().await.value {
								let receipt = model_calls::usage(&late);
								self.repository.transact_task(outside, auth.workspace_id, auth.task_id, move |state, now| {
									dispatch::settle(state, id, receipt, now)
								}).await?;
							}
							break None;
						}
					}
				}
			};
			let Some((Some(response), plan)) = result else {
				retry = PlanRetry::default();
				continue;
			};
			retry = plan;
			let usage = model_calls::usage(&response);

			let refreshed = retry.take().is_some();
			let is_too_large = response
				.as_ref()
				.is_err_and(|error| error.input_rejection().is_some());
			let response_ref = &response;
			let step = self
				.repository
				.transact_task(
					outside,
					auth.workspace_id,
					auth.task_id,
					move |state, now| {
						let rejected = matches!(usage, UsageOutcome::Rejected { .. });
						dispatch::settle(state, id, usage, now)?;
						// A stale response has paid its own bill. Returning the fencing
						// error inside Ok commits that receipt without accepting work.
						if let Err(error) = state.admit(auth, now) {
							return Ok(Err(error));
						}
						match response_ref {
							Ok(reply) => {
								let step = Progress::answer(state, auth, id, reply.clone(), now)?;
								Ok(Ok(InferStep::Done(Action::Progress(step))))
							}
							Err(_) if refreshed && rejected => {
								Progress::retry(state, auth, id)?;
								Ok(Ok(InferStep::Retry))
							}
							Err(_) => {
								let is_paid =
									state.reservations.get(&id).is_some_and(|reservation| {
										reservation.state == ReservationState::Completed
									});
								if !is_paid
									&& is_too_large && refusals < RETRIES
									&& Progress::retry_smaller(state, auth, id, refusals)?
								{
									return Ok(Ok(InferStep::Retry));
								}
								// Nothing answers a lost call later, so the Run asks again
								// while this attempt stays open for a late receipt.
								Progress::retry(state, auth, id)?;
								if is_paid || is_too_large {
									// The same conversation would be refused again, or
									// paid for again without an answer.
									state.leave(auth, Leave::Failed, now)?;
									Ok(Ok(InferStep::Done(Action::Released)))
								} else {
									// Defer parking to `hold()` so suspend -> release_copy ->
									// commit + note_pod_leave -> pods.leave always runs in order.
									Ok(Ok(InferStep::Hold))
								}
							}
						}
					},
				)
				.await??;
			match step {
				InferStep::Done(action) => return Ok((action, false)),
				InferStep::Hold => {
					let error = response.expect_err("Hold only follows Err(response)");
					self.hold(outside, auth, error, Some(RETRY), pre_save)
						.await?;
					return Ok((Action::Released, true));
				}
				InferStep::Retry => {
					refusals += usize::from(is_too_large);
				}
			}
		}
	}
}
