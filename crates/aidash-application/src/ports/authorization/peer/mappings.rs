//! Mapping writes own their transaction; inbound reads hold the resolved credential and policy lease.
use crate::Result;
use crate::tenancy::TenancyScope;
use aidash_domain::{
	identity::peer_mapping::{Mapping, PeerMappingInput},
	nodes::{DeploymentId, NodeAddress, NodeName},
	tenancy::TenantName,
};
use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
#[async_trait]
pub trait MappingWrite: Send {
	async fn policy(&mut self, tenant: &str) -> Result<()>;
	async fn credential_subject(&mut self, tenant: &str, id: Uuid) -> Result<Option<String>>;
	/// Decides whether the writer may set `input`, whose credential acts as
	/// `subject`, in the same transaction as the write.
	async fn authorize(
		&mut self,
		_tenant: &str,
		_input: &PeerMappingInput,
		_subject: &str,
	) -> Result<()> {
		Ok(())
	}
	/// Requires `source` to be registered and enabled at `node`, read in this
	/// transaction once the writer is authorized, so a refused writer learns
	/// nothing of it.
	async fn enabled_registration(
		&mut self,
		tenant: &str,
		node: &NodeName,
		source: &NodeAddress,
	) -> Result<()>;
	/// Refuses a credential no Peer Mapping may bind, whether or not it is
	/// enabled.
	async fn exportable(&mut self, tenant: &str, id: Uuid) -> Result<()>;
	async fn lock_credential(&mut self, tenant: &str, id: Uuid, subject: &str) -> Result<()>;
	async fn insert(&mut self, tenant: &str, input: &PeerMappingInput) -> Result<Option<Mapping>>;
	async fn update(&mut self, tenant: &str, input: &PeerMappingInput) -> Result<Option<Mapping>>;
	async fn history(&mut self, mapping: &Mapping) -> Result<()>;
}
#[async_trait]
pub trait MappingAccess: Send {
	async fn current(
		&mut self,
		tenant: &TenantName,
		node: &NodeName,
		source: &NodeAddress,
		subject: &str,
	) -> Result<Option<Mapping>>;
	/// Whether `source` is still registered and enabled at `node`.
	async fn registered(
		&mut self,
		tenant: &TenantName,
		node: &NodeName,
		source: &NodeAddress,
	) -> Result<bool>;
	fn environment(&mut self) -> &mut Value;
	fn context(&mut self) -> &mut Value;
}
/// Work that borrows one [`MappingWrite`] and leaves the transaction with its scope.
pub type MappingWriteWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn MappingWrite,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

/// What one authority of a mapped or same-Tenant subject does.
pub type MappingAccessWork<'o> = Box<
	dyn for<'s> FnOnce(
			&'s mut dyn MappingAccess,
			crate::outside_tx::Within<'s, 'o>,
		) -> futures_util::future::BoxFuture<'s, Result<()>>
		+ Send
		+ 'o,
>;

#[async_trait]
pub trait MappingRepository: Send + Sync {
	fn deployment(&self) -> &DeploymentId;
	fn with_write<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		scope: &'o TenancyScope,
		enabled: bool,
		work: MappingWriteWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	async fn resolved(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		node: &NodeName,
		source: &NodeAddress,
		subject: &str,
	) -> Result<Option<Mapping>>;
	async fn credential_subject(
		&self,
		outside: &mut crate::OutsideTx,
		mapping: &Mapping,
	) -> Result<Option<String>>;
	fn with_access<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		mapping: Mapping,
		subject: String,
		exclusive: bool,
		work: MappingAccessWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
	/// An authority for a subject of the Tenant's own policy that holds no
	/// credential: a Node of the same Tenant acting for one of its subjects.
	fn with_subject<'o>(
		&'o self,
		outside: &'o mut crate::OutsideTx,
		tenant: TenantName,
		subject: String,
		exclusive: bool,
		work: MappingAccessWork<'o>,
	) -> futures_util::future::BoxFuture<'o, Result<()>>;
}
