//! Native ledger transactions and typed Home RPCs implement the shared message scope.
use crate::{
	domain::*,
	federation::{Federation, Home},
};
use aidash_application::{Result, ports::federation::run_messages::RunMessages};
use async_trait::async_trait;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) struct Messages<'a> {
	pub(crate) federation: &'a Federation,
	pub(crate) run: RunMetadata,
	pub(crate) execution: Option<&'a Run>,
	/// The address of the Node the Run executes at, which names the Run's input
	/// keys at its Home.
	pub(crate) node: String,
}
impl Messages<'_> {
	fn home(&self) -> Home {
		Home::for_delivery(self.federation.clone(), self.run.clone())
	}
}
#[async_trait]
impl RunMessages for Messages<'_> {
	fn node(&self) -> &str {
		self.federation.config.deployment.as_str()
	}
	fn executor(&self) -> &str {
		&self.node
	}
	fn run(&self) -> &RunMetadata {
		&self.run
	}
	async fn inputs(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Vec<aidash_domain::run_input::RunInput>> {
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.run.id)
			.await?;
		self.federation
			.store
			.run_inputs(outside, &scope, self.run.id)
			.await
			.map_err(Into::into)
	}
	async fn has_media(
		&self,
		outside: &mut aidash_application::OutsideTx,
		message: Uuid,
	) -> Result<bool> {
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.run.id)
			.await?;
		self.federation
			.store
			.run_message_has_media(outside, &scope, &[message])
			.await
			.map_err(Into::into)
	}
	async fn sequence(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<i64> {
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.run.id)
			.await?;
		self.federation
			.store
			.run_input_sequence(outside, &scope, self.run.id, key, content)
			.await
			.map_err(Into::into)
	}
	async fn input_limit(&self, outside: &mut aidash_application::OutsideTx) -> Result<usize> {
		let run = self.execution.ok_or_else(|| {
			aidash_application::Error::Invalid("delivery has no executable continuation".into())
		})?;
		self.federation
			.run_message_limit(outside, run)
			.await
			.map_err(Into::into)
	}
	async fn accept(
		&self,
		outside: &mut aidash_application::OutsideTx,
		sender: &str,
		content: &str,
		key: &str,
		limit: usize,
	) -> Result<()> {
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.run.id)
			.await?;
		self.federation
			.store
			.accept_run_message(outside, &scope, self.run.id, sender, content, key, limit)
			.await
			.map_err(Into::into)
	}
	async fn import_and_accept(
		&self,
		outside: &mut aidash_application::OutsideTx,
		history: &[(String, Message)],
		sender: &str,
		content: &str,
		key: &str,
		limit: usize,
	) -> Result<()> {
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.run.id)
			.await?;
		self.federation
			.store
			.import_remote_run_messages_and_accept(
				outside,
				&scope,
				self.run.id,
				history,
				sender,
				content,
				key,
				limit,
			)
			.await
			.map_err(Into::into)
	}
	async fn import_history(
		&self,
		outside: &mut aidash_application::OutsideTx,
		history: &[(String, Message)],
		limit: usize,
	) -> Result<()> {
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.run.id)
			.await?;
		self.federation
			.store
			.import_remote_run_messages(outside, &scope, self.run.id, history, limit)
			.await
			.map_err(Into::into)
	}
	async fn bind(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		message: Uuid,
	) -> Result<()> {
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.run.id)
			.await?;
		self.federation
			.store
			.bind_run_input_message(outside, &scope, self.run.id, key, message)
			.await
			.map_err(Into::into)
	}
	async fn reserve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<bool> {
		Ok(self
			.home()
			.optional_command::<Value>(
				outside,
				"run_message_reserve",
				json!({"run_id":self.run.id,"key":key,"content":content}),
			)
			.await?
			.is_some())
	}
	async fn promote(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
		sequence: i64,
	) -> Result<bool> {
		Ok(self
			.home()
			.optional_command::<Value>(
				outside,
				"run_message_commit",
				json!({"run_id":self.run.id,"key":key,"content":content,"input_seq":sequence}),
			)
			.await?
			.is_some())
	}
	async fn release(
		&self,
		outside: &mut aidash_application::OutsideTx,
		keys: &[String],
	) -> Result<()> {
		self.home()
			.optional_command::<Value>(
				outside,
				"run_message_release",
				json!({"run_id":self.run.id,"keys":keys}),
			)
			.await?;
		Ok(())
	}
	async fn acknowledge(
		&self,
		outside: &mut aidash_application::OutsideTx,
		keys: &[String],
	) -> Result<()> {
		self.home()
			.optional_command::<Value>(
				outside,
				"run_message_ack",
				json!({"run_id":self.run.id,"keys":keys}),
			)
			.await?;
		Ok(())
	}
	async fn delivery(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<Option<Message>> {
		let scope = self
			.federation
			.store
			.run_tenancy(outside, self.run.id)
			.await?;
		if self.local() {
			return self
				.federation
				.store
				.message_record(&scope, self.run.thread_id, "human", content, Some(key))
				.await
				.map(Some)
				.map_err(Into::into);
		}
		self.home()
			.optional_command(
				outside,
				"run_message_delivery",
				json!({"run_id":self.run.id,"key":key,"content":content}),
			)
			.await
			.map_err(Into::into)
	}
	async fn legacy_message(
		&self,
		outside: &mut aidash_application::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<()> {
		self.home()
			.command::<Value>(
				outside,
				"human_message",
				json!({"key":key,"content":content}),
			)
			.await?;
		Ok(())
	}
	async fn snapshot_page(
		&self,
		outside: &mut aidash_application::OutsideTx,
		after: Option<Uuid>,
	) -> Result<SnapshotPage> {
		self.home()
			.command(
				outside,
				"snapshot_page",
				json!({"collection":"messages","after":after}),
			)
			.await
			.map_err(Into::into)
	}
	async fn history_page(
		&self,
		outside: &mut aidash_application::OutsideTx,
		offset: usize,
	) -> Result<Option<Vec<Message>>> {
		self.home()
			.optional_command(
				outside,
				"run_message_history",
				json!({"run_id":self.run.id,"offset":offset}),
			)
			.await
			.map_err(Into::into)
	}
	async fn capability(
		&self,
		outside: &mut aidash_application::OutsideTx,
	) -> Result<Option<Value>> {
		self.home()
			.optional_command(outside, "run_message_delivery_capability", json!({}))
			.await
			.map_err(Into::into)
	}
}
