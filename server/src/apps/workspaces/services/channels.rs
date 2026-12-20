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

/// Keep the authority lock until the Node commits. Uploads originate on the
/// API's original connection even when the Thread has moved to another Cell.
struct ChannelGuard<'a> {
	_authority: Option<crate::database::native::Transaction>,
	upload_source: Option<&'a crate::store::Store>,
	original_home: bool,
}

#[injectable(scope = "request")]
pub async fn channels(#[inject] runtime: Federation, #[inject] actor: Actor) -> Channels {
	Channels { runtime, actor }
}

impl Channels {
	async fn open(
		&self,
		thread: Uuid,
		action: &str,
		require_thread_read: bool,
	) -> Result<(Federation, Lease, ChannelGuard<'_>)> {
		use crate::apps::federation::remote::services::wire::Wire;

		let Actor::Subject(identity) = &self.actor else {
			return Err(Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::Unspecified,
			));
		};
		let directory = &self.runtime.store;
		let location = directory
			.cells
			.thread(&directory.pool, &identity.tenant, thread)
			.await?;
		let runtime = self.runtime.in_cell(&location.placement.cell).await?;
		let store = &runtime.store;
		let (access, authority) = if let Some(home) = &location.placement.home {
			let mut tx = store.pool.begin(&identity.tenancy()?).await?;
			location
				.placement
				.lock_serving(&mut *tx, &identity.tenant, &location.node)
				.await?;
			let (snapshot, guard) = identity
				.lock_on_copy(
					directory,
					&mut *tx,
					&location.node,
					home,
					action == "thread.read",
				)
				.await?;
			let access = Access::from_transaction(
				tx,
				&store.pool,
				store.deployment.as_str(),
				Some(Wire::of_store(store)),
				identity,
				snapshot,
			);
			(access, guard)
		} else {
			let mut access = Access::begin(store, identity).await?;
			location
				.placement
				.lock_serving(&mut **access.tx, &identity.tenant, &location.node)
				.await?;
			(access, None)
		};
		let mut lease = Lease::authorize(access, thread, action, require_thread_read).await?;
		if lease.access_mut().node.as_ref().map(|name| name.as_str())
			!= Some(location.node.as_str())
		{
			return Err(Error::Unavailable("Thread placement changed".into()));
		}
		let guard = ChannelGuard {
			original_home: !directory.cells.multiple()
				&& !location.placement.moved
				&& location.placement.home.is_none()
				&& location.placement.cell == "default"
				&& authority.is_none(),
			_authority: authority,
			upload_source: (location.placement.cell != "default").then_some(directory),
		};
		Ok((runtime, lease, guard))
	}

	pub async fn post_message(
		&self,
		thread: Uuid,
		input: ChannelMessageInput,
	) -> Result<ChannelMessage> {
		crate::http::validate(&input)?;
		use crate::apps::execution::models::subnode_journal::batch;
		let (message, delivered) = batch::retry!(async {
			let (runtime, mut lease, _authority) =
				self.open(thread, "message.create", false).await?;
			batch::begin(&mut **lease.access_mut().tx).await?;
			let result = async {
				let card = crate::authorization::execution::conductor::teams::link_root(
					lease.access_mut(),
					thread,
				)
				.await?;
				// Serialize Root Task selection with concurrent starts and sends.
				let root =
					if crate::apps::workspaces::repositories::conducted::closed(lease.tx(), thread)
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
							&mut lease, thread,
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
					&mut lease,
					thread,
					input.clone(),
				)
				.await?;
				let mut attachments: Vec<_> = message.attachments.iter_mut().collect();
				super::readability::annotate(
					&mut lease,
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
					Some(posting::deliver(&runtime, &mut lease, root, &message).await?)
				} else {
					Some(false)
				};
				if card.is_some() {
					lease.tx().release_savepoint(posting).await?;
				}
				Ok((message, delivered))
			}
			.await;
			let result = batch::finish(&mut **lease.access_mut().tx, result).await;
			lease.finish(result).await
		})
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
		let (runtime, mut lease, _authority) = self.open(thread, "thread.read", true).await?;
		lease.access_mut().lists = true;
		let result = history::page(&runtime.store, &mut lease, thread, input).await;
		let result = match result {
			Ok(mut page) => {
				let mut attachments: Vec<_> = page
					.messages
					.iter_mut()
					.flat_map(|message| message.attachments.iter_mut())
					.collect();
				super::readability::annotate(
					&mut lease,
					thread,
					runtime.config.deployment.as_str(),
					&mut attachments,
				)
				.await
				.map(|()| page)
			}
			Err(error) => Err(error),
		};
		lease.finish(result).await
	}
	/// Attach a finished upload (ADR 0168). An upload whose last PATCH could
	/// not assemble it is assembled first.
	pub async fn attach_upload(
		&self,
		thread: Uuid,
		input: ChannelAttachmentFromUpload,
	) -> Result<ChannelAttachment> {
		crate::http::validate(&input)?;
		crate::apps::uploads::views::ensure_assembled(
			&self.runtime,
			self.actor.clone(),
			input.upload_id,
		)
		.await?;
		let (runtime, mut lease, guard) = self.open(thread, "message.create", true).await?;
		let mut source = if let Some(store) = guard.upload_source {
			// The channel lease already holds the credential on its owner.
			// The upload source may have no credential row for this subject.
			match Access::under_lease_on(lease.access_mut(), &store.pool).await {
				Ok(access) => Some(access),
				Err(error) => return lease.finish(Err(error)).await,
			}
		} else {
			None
		};
		let result = match attachments::from_upload(
			&runtime.store,
			&mut lease,
			source.as_mut(),
			thread,
			&input,
			guard.original_home,
		)
		.await
		{
			Ok(attachments::UploadStep::Attached(attachment)) => Ok(attachment),
			Ok(attachments::UploadStep::Decoding(job)) => {
				// Only a single local owner can hand off private work. Reopen
				// from the same immutable request actor, including its session.
				let decoded = job.measure(lease).await?;
				let (current, mut lease, guard) = self.open(thread, "message.create", true).await?;
				let result = if guard.original_home {
					decoded
						.attach(&current.store, &mut lease, thread, &input)
						.await
				} else {
					Err(Error::Conflict("attachment authority changed".into()))
				};
				return Self::finish_attachment(&current, lease, None, thread, result).await;
			}
			Err(error) => Err(error),
		};
		Self::finish_attachment(&runtime, lease, source, thread, result).await
	}

	async fn finish_attachment(
		runtime: &Federation,
		mut lease: Lease,
		source: Option<Access>,
		thread: Uuid,
		result: Result<ChannelAttachment>,
	) -> Result<ChannelAttachment> {
		let result = match result {
			Ok(mut attachment) => super::readability::annotate(
				&mut lease,
				thread,
				runtime.config.deployment.as_str(),
				&mut [&mut attachment],
			)
			.await
			.map(|()| attachment),
			Err(error) => Err(error),
		};
		// Publish the exclusive home claim first. A lost Node commit can then
		// be retried by this owner on this Thread, even after another move.
		let result = match source {
			Some(access) => access.finish(result).await,
			None => result,
		};
		lease.finish(result).await
	}
	pub async fn describe(
		&self,
		thread: Uuid,
		attachment: Uuid,
		input: ChannelAttachmentDescription,
	) -> Result<ChannelAttachment> {
		crate::http::validate(&input)?;
		let (runtime, mut lease, _authority) = self.open(thread, "message.create", true).await?;
		let result = attachments::describe(
			&runtime.store,
			&mut lease,
			thread,
			attachment,
			&input.description,
		)
		.await;
		lease.finish(result).await
	}
	pub(crate) async fn download(
		&self,
		thread: Uuid,
		attachment: Uuid,
	) -> Result<(ChannelAttachment, attachments::Download)> {
		let (runtime, mut lease, _authority) = self.open(thread, "thread.read", true).await?;
		let result = attachments::download(&runtime.store, &mut lease, thread, attachment).await;
		lease.finish(result).await
	}
}

#[cfg(test)]
mod authority_tests;
