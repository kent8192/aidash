//! Capability loops. The server supervises each as its own named service; every
//! loop finishes its in-flight batch once stopping is signalled.
use crate::background::Passes;
use aidash_application::{
	Result,
	capabilities::{
		processing::{self, ReceiptCursor},
		read_recheck::{self, Schedule},
	},
	ports::capabilities::{
		processing::OperationProcessingRepository, read_recheck::ReadRecheckRepository,
		runner::RunnerTransport,
	},
};
use std::time::{Duration, Instant};
use tokio::sync::watch;
pub async fn execution_loop(
	outside: &mut aidash_application::OutsideTx,
	repository: &dyn OperationProcessingRepository,
	runner: &dyn RunnerTransport,
	mut stopping: watch::Receiver<bool>,
) -> Result<()> {
	let mut cursor = ReceiptCursor::default();
	let mut passes = Passes::new("capabilities.execution", Duration::from_millis(300));
	while !*stopping.borrow() {
		passes
			.run(processing::sweep(outside, repository, runner, &mut cursor))
			.await;
		outside.require_disposed("the next pass")?;
		passes.pause(&mut stopping).await;
	}
	Ok(())
}
/// Apart from the operation sweep, so a slow check delays no other command.
pub async fn read_recheck_loop(
	outside: &mut aidash_application::OutsideTx,
	repository: &dyn ReadRecheckRepository,
	mut stopping: watch::Receiver<bool>,
) -> Result<()> {
	let mut schedule = Schedule::default();
	loop {
		if *stopping.borrow() {
			return Ok(());
		}
		if let Err(error) =
			read_recheck::pass(outside, repository, &mut schedule, Instant::now()).await
		{
			tracing::warn!(%error, "read recheck pass pending");
		}
		outside.require_disposed("the next pass")?;
		let _ = tokio::time::timeout(Duration::from_secs(1), stopping.changed()).await;
	}
}
#[cfg(test)]
mod tests;
