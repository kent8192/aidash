//! Source delivery hook; legacy Hindsight Unit read receipts are retired (ADR 0217).
use crate::{Result, database::native, store::Store};
use aidash_domain::Run;
use uuid::Uuid;

pub(super) async fn accept(
	_store: &Store,
	_tx: &mut native::Transaction,
	_run: &Run,
	_worker: Uuid,
) -> Result<()> {
	Ok(())
}
