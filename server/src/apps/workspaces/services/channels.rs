//! Channel use cases resolved through the request DI context.
use crate::apps::workspaces::{access::Lease, attachments, history, posting, serializers::*};
use crate::{Result, authorization::identity::Actor, federation::Federation};
use reinhardt::injectable;
use uuid::Uuid;

#[derive(Clone)]
pub struct Channels {
	runtime: Federation,
	actor: Actor,
}

#[injectable(scope = "request")]
pub async fn channels(#[inject] runtime: Federation, #[inject] actor: Actor) -> Channels {
	Channels { runtime, actor }
}

impl Channels {
	pub async fn post_message(
		&self,
		thread: Uuid,
		input: ChannelMessageInput,
	) -> Result<ChannelMessage> {
		crate::http::validate(&input)?;
		use crate::apps::execution::models::subnode_journal::batch;
		let (message, delivered) = batch::retry!(async {
			let mut lease =
				Lease::begin_message_create(&self.runtime.store, self.actor.clone(), thread)
					.await?;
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
					&self.runtime.store,
					Some(&self.runtime),
					&mut lease,
					thread,
					input.clone(),
				)
				.await?;
				let mut attachments: Vec<_> = message.attachments.iter_mut().collect();
				super::readability::annotate(
					&mut lease,
					thread,
					self.runtime.config.deployment.as_str(),
					&mut attachments,
				)
				.await?;
				let delivered = if let Some(card) = card.filter(|_| inserted) {
					crate::authorization::execution::conductor::teams::requester_note(
						lease.access_mut(),
						&self.runtime,
						card,
						&mut message.message,
						posting,
					)
					.await?
				} else if let Some(root) = root.filter(|_| inserted) {
					Some(posting::deliver(&self.runtime, &mut lease, root, &message).await?)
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
		let mut lease = Lease::begin(
			&self.runtime.store,
			self.actor.clone(),
			thread,
			"thread.read",
		)
		.await?;
		lease.access_mut().lists = true;
		let result = history::page(&self.runtime.store, &mut lease, thread, input).await;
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
					self.runtime.config.deployment.as_str(),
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
		let mut lease = Lease::begin(
			&self.runtime.store,
			self.actor.clone(),
			thread,
			"message.create",
		)
		.await?;
		let result = attachments::from_upload(&self.runtime.store, &mut lease, thread, input).await;
		let result = match result {
			Ok(mut attachment) => super::readability::annotate(
				&mut lease,
				thread,
				self.runtime.config.deployment.as_str(),
				&mut [&mut attachment],
			)
			.await
			.map(|()| attachment),
			Err(error) => Err(error),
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
		let mut lease = Lease::begin(
			&self.runtime.store,
			self.actor.clone(),
			thread,
			"message.create",
		)
		.await?;
		let result = attachments::describe(
			&self.runtime.store,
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
		let mut lease = Lease::begin(
			&self.runtime.store,
			self.actor.clone(),
			thread,
			"thread.read",
		)
		.await?;
		let result =
			attachments::download(&self.runtime.store, &mut lease, thread, attachment).await;
		lease.finish(result).await
	}
}
