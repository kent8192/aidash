//! Channel use cases resolved through the request DI context.
use crate::apps::workspaces::{access::Lease, attachments, history, posting, serializers::*};
use crate::{
	Error, Result,
	authorization::{access::Access, identity::Actor},
	federation::Federation,
};
use reinhardt::injectable;
use uuid::Uuid;

#[derive(Clone)]
pub struct Channels {
	runtime: Federation,
	actor: Actor,
}

/// Upload routing state for a Channel call; any authority lock guard is held
/// by `Access::scoped_with_opened_tx` until the Node commits. Uploads originate
/// on the API's original connection even when the Thread has moved to another Cell.
struct ChannelGuard<'a> {
	upload_source: Option<&'a crate::store::Store>,
	original_home: bool,
}

#[injectable(scope = "request")]
pub async fn channels(#[inject] runtime: Federation, #[inject] actor: Actor) -> Channels {
	Channels { runtime, actor }
}

impl Channels {
	async fn with_open<T>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		action: &str,
		require_thread_read: bool,
		// The runtime and the guard are passed by value: a closure over several
		// borrowed arguments beside the `Lease` cannot be shown `Send`.
		work: impl for<'l, 's, 'c> AsyncFnOnce(
			Federation,
			&'l mut Lease<'s>,
			ChannelGuard<'c>,
		) -> Result<T>,
	) -> Result<T> {
		use crate::apps::federation::remote::services::wire::Wire;

		let Actor::Subject(identity) = &self.actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		let directory = &self.runtime.store;
		let location = directory
			.cells
			.thread(outside, &directory.pool, &identity.tenant, thread)
			.await?;
		let runtime = self.runtime.in_cell(&location.placement.cell).await?;
		let store = &runtime.store;
		let run_inner = async |access: &mut Access, authority_held: bool| -> Result<T> {
			if crate::apps::identity::services::access::subnode_thread_write(action) {
				crate::apps::workspaces::repositories::conducted::hold(&mut access.tx, thread)
					.await?;
			}
			let resource = access.thread(thread).await.map_err(|error| {
				if action == "thread.read" && error.is_forbidden() {
					Error::NotFound("channel unavailable".into())
				} else {
					error
				}
			})?;
			// Only a posted message reaches the Root Task's Run.
			if action == "message.create" && !require_thread_read {
				crate::apps::workspaces::repositories::channels::hold_subnode_root(access, thread)
					.await?;
			}
			if (require_thread_read || action == "thread.read")
				&& let Err(error) = access.require(&resource, "thread.read").await
			{
				return Err(if action == "thread.read" && error.is_forbidden() {
					Error::NotFound("channel unavailable".into())
				} else {
					error
				});
			}
			if action != "thread.read" {
				access.require(&resource, action).await?;
			}
			if access.node.as_ref().map(|name| name.as_str()) != Some(location.node.as_str()) {
				return Err(Error::Unavailable("Thread placement changed".into()));
			}
			let guard = ChannelGuard {
				original_home: !directory.cells.multiple()
					&& !location.placement.moved
					&& location.placement.home.is_none()
					&& location.placement.cell == "default"
					&& !authority_held,
				upload_source: (location.placement.cell != "default").then_some(directory),
			};
			let mut lease = Lease::from_borrowed(access);
			work(runtime.clone(), &mut lease, guard).await
		};
		if let Some(home) = &location.placement.home {
			let read = action == "thread.read";
			let binding = identity
				.check_home_binding(outside, directory, &store.pool, home, read)
				.await?;
			// The home transaction only proves the caller. What this one starts,
			// such as a continued Root Task, needs its own answers.
			let checks = crate::authorization::identity::OriginChecks::on_copy(
				outside,
				&store.pool,
				identity,
			)
			.await?;
			let scope = identity.tenancy()?;
			Access::scoped_with_opened_tx(
				outside,
				&store.pool,
				&scope,
				async |mut tx| {
					tx.origins = checks;
					if let Err(error) = location
						.placement
						.lock_serving(&mut *tx, &identity.tenant, &location.node)
						.await
					{
						return Err(tx.abandon(error).await);
					}
					let locked = identity
						.lock_on_copy(binding, directory, &mut *tx, &location.node, home)
						.await;
					let (snapshot, guard) = match locked {
						Ok(locked) => locked,
						Err(error) => return Err(tx.abandon(error).await),
					};
					let access = Access::from_transaction(
						tx,
						&store.pool,
						store.deployment.as_str(),
						Some(Wire::of_store(store)),
						identity,
						snapshot,
					);
					Ok((access, guard))
				},
				async |access, authority_held| run_inner(access, authority_held).await,
			)
			.await
		} else {
			Access::scoped(outside, store, identity, async |access| {
				location
					.placement
					.lock_serving(&mut **access.tx, &identity.tenant, &location.node)
					.await?;
				run_inner(access, false).await
			})
			.await
		}
	}

	pub async fn post_message(
		&self,
		thread: Uuid,
		input: ChannelMessageInput,
	) -> Result<ChannelMessage> {
		crate::http::validate(&input)?;
		use crate::apps::execution::models::subnode_journal::batch;
		let (message, delivered) = crate::database::provider_io::run_owner(
			crate::database::provider_io::run_root(async |outside| {
				batch::retry!(outside; async {
					self.with_open(
						outside,
						thread,
						"message.create",
						false,
						async |runtime, lease, _authority| {
							batch::begin(&mut **lease.access_mut().tx).await?;
							let result = async {
								let card =
									crate::authorization::execution::conductor::teams::link_root(
										lease.access_mut(),
										thread,
									)
									.await?;
								// Serialize Root Task selection with concurrent starts and sends.
								let root =
									if crate::apps::workspaces::repositories::conducted::closed(
										lease.tx(),
										thread,
									)
									.await?
									{
										None
									} else {
										crate::apps::workspaces::models::Thread::lock_existing(
											&mut **lease.tx(),
											thread,
										)
										.await?;
										crate::apps::workspaces::repositories::channels::root_execution(
										lease, thread,
									)
									.await?
									};
								let posting = "subnode_channel_post";
								if card.is_some() {
									lease.tx().savepoint(posting).await?;
								}
								let (mut message, inserted) = posting::post(
									&runtime.store,
									Some(&runtime),
									lease,
									thread,
									input.clone(),
								)
								.await?;
								let mut attachments: Vec<_> =
									message.attachments.iter_mut().collect();
								super::readability::annotate(
									lease,
									thread,
									runtime.config.deployment.as_str(),
									&mut attachments,
								)
								.await?;
								let delivered = if let Some(card) = card.filter(|_| inserted) {
									crate::authorization::execution::conductor::teams::requester_note(
										lease.access_mut(),
										&runtime,
										card,
										&mut message.message,
										posting,
									)
									.await?
								} else if let Some(root) = root.filter(|_| inserted) {
									Some(posting::deliver(&runtime, lease, root, &message).await?)
								} else {
									Some(false)
								};
								if card.is_some() {
									lease.tx().release_savepoint(posting).await?;
								}
								Ok((message, delivered))
							}
							.await;
							batch::finish(&mut **lease.access_mut().tx, result).await
						},
					)
					.await
				})
				.await
			}),
		)
		.await?;
		let Some(delivered) = delivered else {
			return Err(crate::Error::Conflict("send_held".into()));
		};
		if delivered {
			self.runtime.notify.notify_waiters();
		}
		Ok(message)
	}

	pub async fn history(
		&self,
		thread: Uuid,
		input: ChannelHistoryQuery,
	) -> Result<ChannelMessagePage> {
		crate::http::validate(&input)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.with_open(
					outside,
					thread,
					"thread.read",
					true,
					async |runtime, lease, _authority| {
						lease.access_mut().lists = true;
						let mut page = history::page(&runtime.store, lease, thread, input).await?;
						let mut attachments: Vec<_> = page
							.messages
							.iter_mut()
							.flat_map(|message| message.attachments.iter_mut())
							.collect();
						super::readability::annotate(
							lease,
							thread,
							runtime.config.deployment.as_str(),
							&mut attachments,
						)
						.await?;
						Ok(page)
					},
				)
				.await
			},
		))
		.await
	}
	/// Attach a finished upload (ADR 0168). An upload whose last PATCH could
	/// not assemble it is assembled first.
	pub async fn attach_upload(
		&self,
		outside: &mut aidash_application::OutsideTx,
		thread: Uuid,
		input: ChannelAttachmentFromUpload,
	) -> Result<ChannelAttachment> {
		crate::http::validate(&input)?;
		crate::apps::uploads::views::ensure_assembled(
			outside,
			&self.runtime,
			self.actor.clone(),
			input.upload_id,
		)
		.await?;
		enum FirstStep {
			Attached(ChannelAttachment),
			Decoding(Box<attachments::PngRead>),
		}
		let step = self
			.with_open(
				outside,
				thread,
				"message.create",
				true,
				async |runtime, lease, guard| {
					let mut source = if let Some(store) = guard.upload_source {
						// The channel lease already holds the credential on its owner.
						// The upload source may have no credential row for this subject.
						Some(Access::under_lease_on(lease.access_mut(), &store.pool).await?)
					} else {
						None
					};
					let result = match attachments::from_upload(
						&runtime.store,
						lease,
						source.as_mut(),
						thread,
						&input,
						guard.original_home,
					)
					.await
					{
						Ok(attachments::UploadStep::Attached(mut attachment)) => {
							super::readability::annotate(
								lease,
								thread,
								runtime.config.deployment.as_str(),
								&mut [&mut attachment],
							)
							.await
							.map(|()| FirstStep::Attached(attachment))
						}
						Ok(attachments::UploadStep::Decoding(job)) => Ok(FirstStep::Decoding(job)),
						Err(error) => Err(error),
					};
					// Publish the exclusive home claim first. A lost Node commit can then
					// be retried by this owner on this Thread, even after another move.
					match source {
						Some(access) => access.finish(result).await,
						None => result,
					}
				},
			)
			.await?;
		match step {
			FirstStep::Attached(attachment) => Ok(attachment),
			FirstStep::Decoding(job) => {
				// Only a single local owner can hand off private work. Reopen
				// from the same immutable request actor, including its session.
				let decoded = job.measure().await?;
				self.with_open(
					outside,
					thread,
					"message.create",
					true,
					async |current, lease, guard| {
						if !guard.original_home {
							return Err(Error::Conflict("attachment authority changed".into()));
						}
						let mut attachment = decoded
							.attach(&current.store, lease, thread, &input)
							.await?;
						super::readability::annotate(
							lease,
							thread,
							current.config.deployment.as_str(),
							&mut [&mut attachment],
						)
						.await?;
						Ok(attachment)
					},
				)
				.await
			}
		}
	}
	pub async fn describe(
		&self,
		thread: Uuid,
		attachment: Uuid,
		input: ChannelAttachmentDescription,
	) -> Result<ChannelAttachment> {
		crate::http::validate(&input)?;
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				self.with_open(
					outside,
					thread,
					"message.create",
					true,
					async |runtime, lease, _authority| {
						attachments::describe(
							&runtime.store,
							lease,
							thread,
							attachment,
							&input.description,
						)
						.await
					},
				)
				.await
			},
		))
		.await
	}
	pub(crate) async fn download(
		&self,
		thread: Uuid,
		attachment: Uuid,
	) -> Result<(ChannelAttachment, attachments::Download)> {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				let (store, allowed) = self
					.with_open(
						&mut *outside,
						thread,
						"thread.read",
						true,
						async |runtime, lease, _authority| {
							let allowed = attachments::allow_download(
								&runtime.store,
								lease,
								thread,
								attachment,
							)
							.await?;
							Ok((runtime.store, allowed))
						},
					)
					.await?;
				allowed.open(&store, outside).await
			},
		))
		.await
	}
}

#[cfg(test)]
mod authority_tests;
