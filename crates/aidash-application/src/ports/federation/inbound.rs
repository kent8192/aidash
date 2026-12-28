//! What accepting an inbound Federation request needs to know about the
//! Deployment and its Tenants (ADR 0064).
use crate::Result;
use aidash_domain::{
	identity::peer_mapping::Mapping,
	nodes::{
		DeploymentId, NodeAddress, NodeName, keys::TrustedDeploymentKeys,
		registration::NodeRegistration,
	},
	tenancy::TenantName,
};
use async_trait::async_trait;

/// Receiving trust belongs to this exact authority record, never globally to
/// the sending Deployment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceivingKeyOwner {
	Registration {
		tenant: TenantName,
		node: NodeName,
		source_node: NodeAddress,
	},
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceivingKeys {
	pub keys: TrustedDeploymentKeys,
	pub keys_revision: i64,
}

#[async_trait]
pub trait InboundRepository: Send + Sync {
	fn deployment(&self) -> &DeploymentId;
	/// `[deployment] federation`: whether this Deployment federates with others.
	fn federation_enabled(&self) -> bool;
	/// Whether this Deployment holds a Deployment Key.
	fn holds_key(&self) -> bool;
	/// Seconds since the epoch.
	fn now(&self) -> u64;
	/// The Tenant that holds `node`, from the Deployment-wide record of Node
	/// names. Opens no Tenant scope.
	async fn node_tenant(
		&self,
		outside: &mut crate::OutsideTx,
		node: &NodeName,
	) -> Result<Option<TenantName>>;
	/// Whether `tenant` has no deletion record.
	async fn tenant_live(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &TenantName,
	) -> Result<bool>;
	/// Permanent name ownership is not live admission.
	async fn node_live(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		node: &NodeName,
	) -> Result<bool>;
	/// An authenticated request may finish only an exact durable obligation.
	/// Implementations bind the original caller, receiver and immutable work.
	async fn closed_node_request(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeAddress,
		sender: &NodeAddress,
		subject: &str,
		request: &crate::federation::inbound::RequestDigest<'_>,
	) -> Result<bool>;
	/// The registration at `receiver` for `sender`, read in `tenant`'s scope.
	async fn registration(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		sender: &NodeAddress,
	) -> Result<Option<NodeRegistration>>;
	/// The enabled Peer Mapping of `(receiver, sender, subject)`.
	async fn mapping(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		sender: &NodeAddress,
		subject: &str,
	) -> Result<Option<Mapping>>;
	/// Whether `subject` is an enabled subject of the Tenant's policy that may
	/// `node.use` the receiving Node.
	async fn subject_may_use(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		subject: &str,
	) -> Result<bool>;
	/// Authentication material only. This read does not establish enabled
	/// authority; admission must separately check the registration.
	async fn receiving_keys(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &ReceivingKeyOwner,
	) -> Result<Option<ReceivingKeys>>;
	/// Records the `jti` of a token from `sender` that verified at `receiver`
	/// in `tenant`, until `expires_at` (seconds since the epoch). `false` means
	/// the key `(tenant, receiver, sender, jti)` was already recorded: a replay.
	/// An error means the record could not be written; admission must refuse.
	/// Implementations also delete the Node's expired records.
	async fn record_token(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &TenantName,
		receiver: &NodeName,
		sender: &DeploymentId,
		jti: uuid::Uuid,
		expires_at: u64,
	) -> Result<bool>;
	/// Atomically advances only this owner's authentication material and its
	/// keys revision. Match BOTH revisions, enabled authority and non-quarantine
	/// under the existing Tenant/Node authority locks, rechecking live Tenant and
	/// receiving Node. Preserve permissions, authorization revision and cursors.
	/// False means admission must fail closed or fully reload and revalidate;
	/// a stale snapshot must never be written unconditionally after a conflict.
	async fn advance_keys(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &ReceivingKeyOwner,
		expected_keys_revision: i64,
		expected_authorization_revision: i64,
		keys: &TrustedDeploymentKeys,
	) -> Result<bool>;
	/// Advances only a registration's crypto state for the exact authenticated
	/// durable request. Recheck the real durable proof in the SAME locked Tenant
	/// transaction, both revisions and quarantine. A live Node/enabled registration
	/// is not required; never restore enabled/permissions or change authorization.
	/// Pass the actual signed subject and request unchanged to the proof owner.
	#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins both revisions and the signed request.
	async fn advance_recovery_keys(
		&self,
		outside: &mut crate::OutsideTx,
		owner: &ReceivingKeyOwner,
		expected_keys_revision: i64,
		expected_authorization_revision: i64,
		keys: &TrustedDeploymentKeys,
		subject: &str,
		request: &crate::federation::inbound::RequestDigest<'_>,
	) -> Result<bool>;
}
