//! Persist broker proofs and token families atomically with identity authority.
use crate::{
	OutsideTx, Result,
	authorization::desktop::{Exchange, Renewal, Revocation, Start, Started, Tokens},
};
use async_trait::async_trait;

#[async_trait]
pub trait DesktopProtocol: Send + Sync {
	async fn start(&self, outside: &mut OutsideTx, input: Start) -> Result<Started>;
	async fn exchange(&self, outside: &mut OutsideTx, input: Exchange) -> Result<Tokens>;
	async fn refresh(&self, outside: &mut OutsideTx, input: Renewal) -> Result<Tokens>;
	async fn revoke(&self, outside: &mut OutsideTx, input: Revocation) -> Result<()>;
}
