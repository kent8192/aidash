//! A Correction Request binds exact files to a visible Completion Message.
use crate::{Error, Result, authorization::access::Access};
use aidash_domain::{Message, deliverable::CorrectionRequest};
use uuid::Uuid;

pub(crate) async fn source(
	access: &mut Access,
	thread: Uuid,
	request: &CorrectionRequest,
) -> Result<Message> {
	let record = access
		.thread_record(thread, "message", request.completion_message_id)
		.await?;
	let message: Message = serde_json::from_value(record)?;
	let completion = message.completion.as_ref().ok_or_else(|| {
		Error::Invalid("A Correction Request must name a Completion Message".into())
	})?;
	request.validate_source(completion)?;
	Ok(message)
}
