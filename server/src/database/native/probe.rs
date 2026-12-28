//! A connectionless executor that accepts savepoint statements and refuses queries.
use super::{Pool, Transaction};
use async_trait::async_trait;
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::{QueryResult, QueryValue, Row, TransactionExecutor, error::Result};

pub(crate) fn transaction(
	pool: Pool,
	transport: impl TransactionExecutor + 'static,
) -> Transaction {
	Transaction::new(
		Box::new(super::poison::Remembering::new(Box::new(transport))),
		pool,
		None,
	)
}

#[derive(Clone, Default)]
pub(crate) struct SavepointProbe;

impl SavepointProbe {
	/// A transaction whose statements reach this probe instead of a connection.
	pub(crate) fn transaction(&self, pool: Pool) -> Transaction {
		transaction(pool, self.clone())
	}
	fn refused<T>() -> Result<T> {
		Err(FrameworkError::Validation(
			"savepoint probe executes no queries".into(),
		))
	}
}

#[async_trait]
impl TransactionExecutor for SavepointProbe {
	async fn execute(&mut self, _: &str, _: Vec<QueryValue>) -> Result<QueryResult> {
		Self::refused()
	}
	async fn fetch_one(&mut self, _: &str, _: Vec<QueryValue>) -> Result<Row> {
		Self::refused()
	}
	async fn fetch_all(&mut self, _: &str, _: Vec<QueryValue>) -> Result<Vec<Row>> {
		Self::refused()
	}
	async fn fetch_optional(&mut self, _: &str, _: Vec<QueryValue>) -> Result<Option<Row>> {
		Self::refused()
	}
	async fn commit(self: Box<Self>) -> Result<()> {
		Ok(())
	}
	async fn rollback(self: Box<Self>) -> Result<()> {
		Ok(())
	}
	async fn savepoint(&mut self, _: &str) -> Result<()> {
		Ok(())
	}
	async fn release_savepoint(&mut self, _: &str) -> Result<()> {
		Ok(())
	}
	async fn rollback_to_savepoint(&mut self, _: &str) -> Result<()> {
		Ok(())
	}
}
