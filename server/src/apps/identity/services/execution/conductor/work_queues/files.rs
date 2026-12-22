//! Keep only a reference to the archived source in Card state. A recipient
//! receives its own attachment IDs in a ledger entry, including on first wake.
use super::*;
use crate::apps::workspaces::models::ChannelAttachment;
use crate::apps::workspaces::models::Publisher;
use reinhardt::core::exception::Error as FrameworkError;
use std::fmt::Write as _;

use aidash_domain::topology::work_queue::execution::Exchange;

#[allow(clippy::too_many_arguments)]
pub(super) async fn archive(
	access: &mut Access,
	f: &Federation,
	run: &Run,
	root_task: Uuid,
	key: &str,
	text: &str,
	exchange_id: Uuid,
	input: &Value,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<Exchange> {
	access
		.require_thread(run.thread_id, "message.create")
		.await?;
	let sender = run
		.metadata()
		.executor_subject(f.config.deployment.as_str());
	let audience =
		crate::store::Store::resolve_run_audience(&mut **access.tx, Some(run.id), run.thread_id)
			.await?;
	let msg_key = format!("wq-file-source:{key}");
	let message = crate::apps::workspaces::models::Message::publish_message(
		&mut **access.tx,
		crate::apps::workspaces::models::NewMessage {
			thread: run.thread_id,
			sender: &sender,
			content: text,
			key: Some(&msg_key),
			publisher: Publisher::Run(run.id),
			cause,
		},
		audience,
	)
	.await?;
	let paths: Vec<String> = serde_json::from_value(input["files"].clone())?;
	let ids = paths
		.iter()
		.map(|path| Uuid::new_v5(&exchange_id, path.as_bytes()))
		.collect::<Vec<_>>();
	let files = ChannelAttachment::attach_exchange(
		&mut **access.tx,
		&message,
		exchange_id,
		&ids,
		&f.store.capacity,
	)
	.await?;
	crate::apps::drives::jobs::archive_exchange(
		access,
		run,
		root_task,
		exchange_id,
		&message,
		&files,
	)
	.await?;
	Ok(Exchange {
		source: message.id,
		thread: message.thread_id,
		publisher: run.id,
		sender,
		request_id: None,
	})
}

/// The copies of `exchange` that go with `notices` to `recipient`. An External
/// Agent seat gets one for each Ask that carries `text`, so that no Ask reads the
/// files of another one. Everyone else gets one.
pub(super) fn addressed(
	work: &aidash_domain::topology::team::Work,
	notices: &[Notice],
	recipient: &str,
	text: &str,
	exchange: &Exchange,
) -> Vec<Exchange> {
	let messages = notices
		.iter()
		.filter(|notice| notice.recipient.as_deref() == Some(recipient))
		.flat_map(|notice| notice.messages.iter().cloned())
		.collect();
	let mut copies: Vec<_> = work
		.split_by_request(recipient, messages)
		.into_iter()
		.filter(|(_, messages)| messages.iter().any(|message| message.ends_with(text)))
		.map(|(request_id, _)| Exchange {
			request_id,
			..exchange.clone()
		})
		.collect();
	if copies.is_empty() {
		copies.push(exchange.clone());
	}
	copies
}

pub(super) async fn deliver(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	receiver: Uuid,
	exchange: &Exchange,
	cause: Option<(i64, &str, Uuid)>,
) -> Result<()> {
	let run = RunInput::inbox_receiver(&mut **tx, receiver).await?;
	let key = aidash_domain::run_input::ask_notice_key(
		&format!(
			"{}item-files:{}:{receiver}{}",
			aidash_domain::run_input::TEAM_NOTICE_PREFIX,
			exchange.source,
			aidash_domain::run_input::TEAM_FILE_EXCHANGE_SUFFIX
		),
		exchange.request_id.as_deref(),
	);
	let mut files = ChannelAttachment::objects()
		.filter(ChannelAttachment::field_thread_id().eq(exchange.thread))
		.filter(ChannelAttachment::field_message_key().eq(Some(exchange.source)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(FrameworkError::from)?;
	if files.is_empty() {
		return Err(Error::Conflict(
			"The source attachments are no longer available.".into(),
		));
	}
	files.sort_by_key(|file| file.position);
	let mut content = String::from("Thread Attachments:");
	for file in &files {
		let id = ChannelAttachment::exchanged_id(file.id, &key);
		let _ = write!(
			content,
			"\n- {:?} · attachment {id} · SHA-256 {} ({} bytes)",
			file.filename, file.sha256, file.size_bytes
		);
	}
	let (message, inserted) = crate::apps::workspaces::models::Message::publish_message_keyed(
		&mut **tx,
		crate::apps::workspaces::models::NewMessage {
			thread: run.thread_id,
			sender: &exchange.sender,
			content: &content,
			key: Some(&key),
			publisher: Publisher::Run(exchange.publisher),
			cause,
		},
		aidash_domain::provenance::Audience::Run(receiver),
	)
	.await?;
	if inserted {
		ChannelAttachment::copy_exchange(&mut **tx, &files, &message, &key).await?;
	}
	RunInput::team_message(
		&mut **tx,
		store.deployment.as_str(),
		receiver,
		&message,
		&key,
		1_048_576,
	)
	.await?;
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut **tx,
		receiver,
		message.thread_id,
		&[("message".into(), message.id)],
	)
	.await?;
	Ok(())
}

pub(super) async fn flush(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	state: &mut Saved,
	queue: &str,
	item: &str,
	recipient: &str,
	run_id: Uuid,
) -> Result<()> {
	let Some(exchanges) = state
		.runtime
		.queues
		.get_mut(queue)
		.and_then(|q| q.update_progress(item, |prog| prog.files.remove(recipient)))
		.flatten()
	else {
		return Ok(());
	};
	for exchange in &exchanges {
		deliver(store, tx, run_id, exchange, state.cause()).await?;
	}
	// Keep the references: a replacement Run for this Participant receives them again.
	if let Some(q) = state.runtime.queues.get_mut(queue) {
		q.update_progress(item, |prog| {
			prog.delivered_files
				.entry(recipient.to_owned())
				.or_default()
				.extend(exchanges);
		});
	}
	Ok(())
}
