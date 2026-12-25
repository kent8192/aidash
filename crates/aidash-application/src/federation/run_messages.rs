//! Home reservations, executor-ledger admission and replay keep their durable ordering.
use crate::{Error, Result, ports::federation::run_messages::RunMessages};
use aidash_domain::{Message, run_input::remote};

pub async fn admit(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
	sender: &str,
	content: &str,
	key: &str,
	limit: usize,
) -> Result<()> {
	if let Some(input) = scope
		.inputs(outside)
		.await?
		.into_iter()
		.find(|input| input.idempotency_key == key)
	{
		if input.content != content {
			return Err(Error::Conflict("run message idempotency key reused".into()));
		}
		if let Some(message) = input.message_id
			&& scope.has_media(outside, message).await?
		{
			return Err(Error::Conflict(
				"run message idempotency key reused with media".into(),
			));
		}
		if !scope.local() && !recover_home(outside, scope, key, content).await? {
			return Err(Error::Conflict(
				"remote home cannot persist run message admission".into(),
			));
		}
		return Ok(());
	}
	let history = if scope.local() {
		vec![]
	} else {
		historical_batch(outside, scope).await?
	};
	let reserved = if scope.local() {
		false
	} else if reserve(outside, scope, key, content).await? {
		true
	} else {
		return Err(Error::Conflict(
			"remote home cannot atomically reserve run messages".into(),
		));
	};
	let admission = if reserved {
		scope
			.import_and_accept(outside, &history, sender, content, key, limit)
			.await
	} else {
		scope.accept(outside, sender, content, key, limit).await
	};
	if let Err(error) = admission {
		if matches!(error, Error::Conflict(_))
			&& recover_historical(outside, scope, key, content).await?
		{
			if reserved {
				commit(outside, scope, key, content).await?;
			}
			return Ok(());
		}
		if !scope.local() {
			match scope.sequence(outside, key, content).await {
				Ok(_) => {
					commit(outside, scope, key, content).await?;
					return Ok(());
				}
				Err(Error::Conflict(_)) => release(outside, scope, &[key.to_owned()]).await?,
				Err(error) => return Err(error),
			}
		}
		return Err(error);
	}
	if reserved {
		commit(outside, scope, key, content).await?;
	}
	Ok(())
}

pub async fn reserve(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
	key: &str,
	content: &str,
) -> Result<bool> {
	if scope.local() {
		return Ok(true);
	}
	scope.reserve(outside, key, content).await
}

pub async fn promote(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
	key: &str,
	content: &str,
) -> Result<bool> {
	if scope.local() {
		return Ok(true);
	}
	let sequence = scope.sequence(outside, key, content).await?;
	scope.promote(outside, key, content, sequence).await
}

pub async fn commit(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
	key: &str,
	content: &str,
) -> Result<()> {
	if !promote(outside, scope, key, content).await? {
		return Err(Error::Conflict(
			"remote home cannot persist run message admission".into(),
		));
	}
	Ok(())
}

pub async fn recover_home(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
	key: &str,
	content: &str,
) -> Result<bool> {
	match promote(outside, scope, key, content).await {
		Ok(supported) => Ok(supported),
		Err(Error::Conflict(_)) => {
			// Try the durable acknowledgement before reserving pre-ledger history.
			if !reserve(outside, scope, key, content).await? {
				return Ok(false);
			}
			commit(outside, scope, key, content).await?;
			Ok(true)
		}
		Err(error) => Err(error),
	}
}

pub async fn release(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
	keys: &[String],
) -> Result<()> {
	if scope.local() || keys.is_empty() {
		return Ok(());
	}
	scope.release(outside, keys).await
}

pub async fn acknowledge(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
	keys: &[String],
) -> Result<()> {
	if scope.local() || keys.is_empty() {
		return Ok(());
	}
	scope.acknowledge(outside, keys).await
}

pub async fn acknowledge_observed(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
) -> Result<()> {
	if scope.local() || scope.run().observed_input_seq == 0 {
		return Ok(());
	}
	let keys: Vec<_> = scope
		.inputs(outside)
		.await?
		.into_iter()
		.filter(|input| input.seq <= scope.run().observed_input_seq)
		.map(|input| input.idempotency_key)
		.collect();
	for chunk in keys.chunks(100) {
		acknowledge(outside, scope, chunk).await?;
	}
	Ok(())
}

async fn snapshot_messages(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
) -> Result<Vec<Message>> {
	let mut messages = Vec::new();
	let mut after = None;
	loop {
		let page = scope.snapshot_page(outside, after).await?;
		messages.extend(
			page.items
				.into_iter()
				.map(serde_json::from_value)
				.collect::<std::result::Result<Vec<Message>, _>>()?,
		);
		let Some(next) = page.next else {
			return Ok(messages);
		};
		if after.is_some_and(|previous| next <= previous) {
			return Err(Error::upstream(
				crate::upstream::Service::Federation,
				"read peer messages",
				"peer snapshot cursor did not advance",
			));
		}
		after = Some(next);
	}
}

pub async fn record(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
	key: &str,
	content: &str,
) -> Result<Message> {
	if let Some(message) = scope.delivery(outside, key, content).await? {
		return Ok(message);
	}
	scope.legacy_message(outside, key, content).await?;
	let full_key = remote::full_key(scope.executor(), scope.run().task_id, key);
	snapshot_messages(outside, scope)
		.await?
		.into_iter()
		.find(|message| message.idempotency_key.as_deref() == Some(&full_key))
		.ok_or_else(|| {
			Error::upstream(
				crate::upstream::Service::Federation,
				"read peer messages",
				"legacy peer did not expose delivered message",
			)
		})
}

pub async fn history(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
) -> Result<Vec<Message>> {
	if scope.local() {
		return Ok(vec![]);
	}
	let mut messages = Vec::new();
	loop {
		let Some(page) = scope.history_page(outside, messages.len()).await? else {
			let legacy = snapshot_messages(outside, scope).await?;
			if legacy.len() == 100 {
				return Err(Error::upstream(
					crate::upstream::Service::Federation,
					"read peer messages",
					"legacy peer message snapshot may omit run history",
				));
			}
			messages.extend(remote::legacy_history(
				scope.executor(),
				scope.run(),
				legacy,
			));
			return Ok(messages);
		};
		let count = page.len();
		messages.extend(page);
		if count < 4 {
			return Ok(messages);
		}
	}
}

pub async fn historical_batch(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
) -> Result<Vec<(String, Message)>> {
	Ok(remote::historical_batch(
		scope.executor(),
		scope.run(),
		history(outside, scope).await?,
	)?)
}

pub async fn reconcile(outside: &mut crate::OutsideTx, scope: &dyn RunMessages) -> Result<()> {
	if scope.local() {
		return Ok(());
	}
	let limit = scope.input_limit(outside).await?;
	let history = historical_batch(outside, scope).await?;
	scope.import_history(outside, &history, limit).await
}

pub async fn recover_historical(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
	key: &str,
	content: &str,
) -> Result<bool> {
	if scope.local() {
		return Ok(false);
	}
	reconcile(outside, scope).await?;
	Ok(scope
		.inputs(outside)
		.await?
		.iter()
		.any(|input| input.idempotency_key == key && input.content == content))
}

pub async fn require_terminal_safe_delivery(
	outside: &mut crate::OutsideTx,
	scope: &dyn RunMessages,
) -> Result<()> {
	if scope.local() {
		return Ok(());
	}
	match scope.capability(outside).await? {
		Some(capability) if capability["protocol"].as_u64() == Some(2) => Ok(()),
		_ => Err(Error::Conflict(
			"remote home does not support fenced run-message publication and completion".into(),
		)),
	}
}

pub async fn deliver(outside: &mut crate::OutsideTx, scope: &dyn RunMessages) -> Result<()> {
	if scope.local() {
		return Ok(());
	}
	for input in scope.inputs(outside).await? {
		if input.message_id.is_some() && input.seq <= scope.run().observed_input_seq {
			continue;
		}
		if !recover_home(outside, scope, &input.idempotency_key, &input.content).await? {
			tracing::debug!(run_id=%scope.run().id, "older home does not support remote message reservations");
		}
		let message = record(outside, scope, &input.idempotency_key, &input.content).await?;
		remote::validate_delivery(
			scope.executor(),
			scope.run(),
			&input.idempotency_key,
			&input.content,
			&message,
		)?;
		scope
			.bind(outside, &input.idempotency_key, message.id)
			.await?;
	}
	Ok(())
}

#[cfg(test)]
mod tests;
