use aidash_application::{
	federation::inbound::RequestDigest,
	ports::federation::inbound::{InboundRepository, ReceivingKeyOwner, ReceivingKeys},
};
use aidash_domain::{
	identity::peer_mapping::Mapping,
	nodes::{
		DeploymentId, NodeAddress, NodeName, keys::TrustedDeploymentKeys,
		registration::NodeRegistration,
	},
	tenancy::TenantName,
};
use aidash_server::federation::Federation;
use async_trait::async_trait;

/// Only time is virtual. All authority/key reads and writes delegate to the
/// restarted production PostgreSQL adapter, with no production test seam.
pub struct Clock<'a>(pub &'a Federation, pub u64);
#[async_trait]
impl InboundRepository for Clock<'_> {
	fn deployment(&self) -> &DeploymentId {
		self.0.deployment()
	}
	fn federation_enabled(&self) -> bool {
		self.0.federation_enabled()
	}
	fn holds_key(&self) -> bool {
		self.0.holds_key()
	}
	fn now(&self) -> u64 {
		self.1
	}
	async fn node_tenant(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		node: &NodeName,
	) -> aidash_application::Result<Option<TenantName>> {
		self.0.node_tenant(outside, node).await
	}
	async fn tenant_live(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
	) -> aidash_application::Result<bool> {
		self.0.tenant_live(outside, tenant).await
	}
	async fn node_live(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		node: &NodeName,
	) -> aidash_application::Result<bool> {
		self.0.node_live(outside, tenant, node).await
	}
	async fn closed_node_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeAddress,
		sender: &NodeAddress,
		subject: &str,
		request: &RequestDigest<'_>,
	) -> aidash_application::Result<bool> {
		self.0
			.closed_node_request(outside, tenant, receiver, sender, subject, request)
			.await
	}

	async fn registration(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		sender: &NodeAddress,
	) -> aidash_application::Result<Option<NodeRegistration>> {
		self.0.registration(outside, tenant, receiver, sender).await
	}
	async fn mapping(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		sender: &NodeAddress,
		subject: &str,
	) -> aidash_application::Result<Option<Mapping>> {
		self.0
			.mapping(outside, tenant, receiver, sender, subject)
			.await
	}
	async fn subject_may_use(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		subject: &str,
	) -> aidash_application::Result<bool> {
		self.0
			.subject_may_use(outside, tenant, receiver, subject)
			.await
	}
	async fn receiving_keys(
		&self,
		outside: &mut aidash_application::OutsideTx,
		owner: &ReceivingKeyOwner,
	) -> aidash_application::Result<Option<ReceivingKeys>> {
		self.0.receiving_keys(outside, owner).await
	}
	async fn record_token(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		sender: &DeploymentId,
		jti: uuid::Uuid,
		expires_at: u64,
	) -> aidash_application::Result<bool> {
		self.0
			.record_token(outside, tenant, receiver, sender, jti, expires_at)
			.await
	}
	async fn advance_keys(
		&self,
		outside: &mut aidash_application::OutsideTx,
		owner: &ReceivingKeyOwner,
		kr: i64,
		ar: i64,
		keys: &TrustedDeploymentKeys,
	) -> aidash_application::Result<bool> {
		self.0.advance_keys(outside, owner, kr, ar, keys).await
	}
	async fn advance_recovery_keys(
		&self,
		outside: &mut aidash_application::OutsideTx,
		owner: &ReceivingKeyOwner,
		kr: i64,
		ar: i64,
		keys: &TrustedDeploymentKeys,
		subject: &str,
		request: &RequestDigest<'_>,
	) -> aidash_application::Result<bool> {
		self.0
			.advance_recovery_keys(outside, owner, kr, ar, keys, subject, request)
			.await
	}
}
