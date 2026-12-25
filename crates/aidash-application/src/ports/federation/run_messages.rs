//! One Home/executor ledger scope preserves atomic import and durable message fences.
use crate::Result;
use aidash_domain::{Message, RunMetadata, SnapshotPage, run_input::RunInput};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;

#[async_trait]
pub trait RunMessages: Send + Sync {
	/// The Deployment this scope runs in.
	fn node(&self) -> &str;
	/// The address of the Node the Run executes at, which names the Run's input
	/// keys at its Home.
	fn executor(&self) -> &str;
	fn run(&self) -> &RunMetadata;
	fn local(&self) -> bool {
		self.run().is_local(self.node())
	}
	async fn inputs(&self, outside: &mut crate::OutsideTx) -> Result<Vec<RunInput>>;
	async fn has_media(&self, outside: &mut crate::OutsideTx, message: Uuid) -> Result<bool>;
	async fn sequence(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<i64>;
	async fn input_limit(&self, outside: &mut crate::OutsideTx) -> Result<usize>;
	async fn accept(
		&self,
		outside: &mut crate::OutsideTx,
		sender: &str,
		content: &str,
		key: &str,
		limit: usize,
	) -> Result<()>;
	/// Import Home history and accept the new correction in the same transaction.
	async fn import_and_accept(
		&self,
		outside: &mut crate::OutsideTx,
		history: &[(String, Message)],
		sender: &str,
		content: &str,
		key: &str,
		limit: usize,
	) -> Result<()>;
	async fn import_history(
		&self,
		outside: &mut crate::OutsideTx,
		history: &[(String, Message)],
		limit: usize,
	) -> Result<()>;
	async fn bind(&self, outside: &mut crate::OutsideTx, key: &str, message: Uuid) -> Result<()>;
	async fn reserve(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<bool>;
	async fn promote(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		content: &str,
		sequence: i64,
	) -> Result<bool>;
	async fn release(&self, outside: &mut crate::OutsideTx, keys: &[String]) -> Result<()>;
	async fn acknowledge(&self, outside: &mut crate::OutsideTx, keys: &[String]) -> Result<()>;
	async fn delivery(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<Option<Message>>;
	async fn legacy_message(
		&self,
		outside: &mut crate::OutsideTx,
		key: &str,
		content: &str,
	) -> Result<()>;
	async fn snapshot_page(
		&self,
		outside: &mut crate::OutsideTx,
		after: Option<Uuid>,
	) -> Result<SnapshotPage>;
	async fn history_page(
		&self,
		outside: &mut crate::OutsideTx,
		offset: usize,
	) -> Result<Option<Vec<Message>>>;
	async fn capability(&self, outside: &mut crate::OutsideTx) -> Result<Option<Value>>;
}
