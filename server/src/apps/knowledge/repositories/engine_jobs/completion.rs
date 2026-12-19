//! Natural retirement completion check after retiring legacy Hindsight non-built-in providers.
use crate::{Result, store::Store};
use aidash_domain::generation::requests::Request;

pub(crate) async fn completion_ready(_store: &Store, _job: &Request) -> Result<bool> {
	Ok(true)
}
