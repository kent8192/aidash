//! Periodic generation recovery is process work, independent of the web server.
use crate::background::Passes;
use aidash_application::Result;
use std::{future::Future, time::Duration};

/// Recovery remains alive while workers drain; the owning supervisor cancels it.
/// The server composes one pass, which is the one its HTTP entry points use too.
pub async fn run<F>(mut pass: impl FnMut() -> F) -> Result<()>
where
	F: Future<Output = Result<usize>>,
{
	let mut passes = Passes::new("generation.reconciliation", Duration::from_millis(500));
	loop {
		passes.run(pass()).await;
		passes.wait().await;
	}
}
