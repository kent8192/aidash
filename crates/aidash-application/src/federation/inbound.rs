//! One function decides every inbound Federation exchange, whatever carried it
//! (ADR 0064). Every step fails closed.
use crate::{
	Error, Result,
	ports::federation::inbound::{InboundRepository, ReceivingKeyOwner},
};
use aidash_capability::federation::RequestBinding;
use aidash_domain::ForbiddenReason;
use aidash_domain::{
	federation::protocol::CURRENT,
	nodes::{NodeAddress, registration::Counterpart},
	tenancy::TenantName,
};
use uuid::Uuid;

/// How long past its `exp` a verified token's `jti` stays recorded.
pub const TOKEN_RECORD_GRACE_SECS: u64 = 30;

/// What the transport knows before anything is checked. The receiver, sender
/// and subject of a token are the unverified claims; `accept` verifies them.
#[derive(Debug, Clone)]
pub struct Inbound {
	pub receiver: NodeAddress,
	pub sender: NodeAddress,
	/// The sending subject's key in the sending Tenant's policy, or empty when
	/// the request acts as the sending Node itself.
	pub subject: String,
	pub proof: Proof,
}

/// What stands behind an inbound request.
#[derive(Debug, Clone)]
pub enum Proof {
	/// Built by `LocalTransport` for an exchange inside this process, and by
	/// nothing else: the sender and subject are what the server already
	/// authenticated.
	InProcess,
	/// A compact Federation token, not yet verified.
	Token(String),
}

/// The request a token is bound to.
#[derive(Debug, Clone, Copy)]
pub struct RequestDigest<'a> {
	pub method: &'a str,
	/// The path under `/federation/v0.1` with its query.
	pub path: &'a str,
	pub body: &'a [u8],
}

/// How the sender acts at the receiving Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Acting {
	/// A subject of the receiving Tenant's own policy: the policy decides, and
	/// `node.use` gates the Node.
	SameTenant { subject: String },
	/// A subject of another Tenant, mapped to a local credential.
	Mapped {
		credential_id: Uuid,
		subject: String,
	},
	/// The sending Node itself, with no subject: a callback that a grant or a
	/// transaction authorizes, never a read of the Tenant's data on a subject's
	/// behalf.
	Node,
}

/// An inbound request that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admitted {
	/// The receiving Node's Tenant.
	pub tenant: TenantName,
	pub receiver: NodeAddress,
	pub sender: NodeAddress,
	pub acting: Acting,
}

impl Admitted {
	/// The subject the request acts for, if it names one.
	pub fn subject(&self) -> Option<&str> {
		match &self.acting {
			Acting::SameTenant { subject } | Acting::Mapped { subject, .. } => Some(subject),
			Acting::Node => None,
		}
	}
}

/// Every refusal up to and including the signature answers the same
/// `Unauthorized`, so a caller cannot tell a wrong Node name from a wrong key.
pub async fn accept(
	outside: &mut crate::OutsideTx,
	inbound: Inbound,
	request: &RequestDigest<'_>,
	repository: &dyn InboundRepository,
) -> Result<Admitted> {
	let Inbound {
		receiver,
		sender,
		subject,
		proof,
	} = inbound;
	let own = repository.deployment();
	// 1. The request is for a Node of this Deployment.
	if receiver.deployment != *own {
		return Err(Error::Unauthorized);
	}
	// 2. The receiving Node names a Tenant.
	let tenant = repository
		.node_tenant(outside, &receiver.node)
		.await?
		.ok_or(Error::Unauthorized)?;
	// 3. The Tenant is not deleted: its Nodes refuse Federation (ADR 0060).
	if !repository.tenant_live(outside, &tenant).await? {
		return Err(Error::Unauthorized);
	}
	// 4. The sender.
	let sender_tenant = match (&proof, sender.deployment == *own) {
		(Proof::InProcess, true) => {
			let holder = repository
				.node_tenant(outside, &sender.node)
				.await?
				.ok_or(Error::Unauthorized)?;
			if !repository.tenant_live(outside, &holder).await? {
				return Err(Error::Unauthorized);
			}
			Some(holder)
		}
		(Proof::Token(_), false) => {
			if !repository.federation_enabled() || !repository.holds_key() {
				return Err(Error::Unauthorized);
			}
			None
		}
		// A sender of this Deployment over HTTP, or a token carried in process.
		_ => return Err(Error::Unauthorized),
	};
	// 5. Within a Tenant, no registration or mapping: the policy decides.
	if sender_tenant.as_ref() == Some(&tenant) {
		require_node_authority(
			outside,
			repository,
			&tenant,
			&receiver,
			&sender,
			&subject,
			sender_tenant.as_ref(),
			true,
			request,
		)
		.await?;
		if subject.is_empty() {
			return Ok(Admitted {
				tenant,
				receiver,
				sender,
				acting: Acting::Node,
			});
		}
		// 7. Policy.
		if !repository
			.subject_may_use(outside, &tenant, &receiver.node, &subject)
			.await?
		{
			return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
		}
		return Ok(Admitted {
			tenant,
			receiver,
			sender,
			acting: Acting::SameTenant { subject },
		});
	}
	// 6. Another Tenant: a Node Registration, and for a Node of another
	// Deployment a signature that verifies with the key it pinned.
	let registration = repository
		.registration(outside, &tenant, &receiver.node, &sender)
		.await?
		.ok_or(Error::Unauthorized)?;
	let owner = ReceivingKeyOwner::Registration {
		tenant: tenant.clone(),
		node: receiver.node.clone(),
		source_node: sender.clone(),
	};
	let mut advancement = None;
	let mut token = None;
	match (&proof, &registration.counterpart) {
		(Proof::InProcess, Counterpart::SameDeployment) => {}
		(Proof::Token(raw), Counterpart::OtherDeployment { .. }) => {
			let stored = repository
				.receiving_keys(outside, &owner)
				.await?
				.ok_or(Error::Unauthorized)?;
			let (claims, candidate) = super::registrations::verify_request(
				raw,
				&sender.deployment,
				&stored.keys,
				repository.now(),
				&RequestBinding {
					protocol: CURRENT,
					method: request.method,
					path: request.path,
					body: request.body,
				},
			)?;
			advancement = candidate.map(|keys| (stored.keys_revision, keys));
			token = Some((claims.jti, claims.exp));
			if claims.iss != sender.deployment.as_str()
				|| claims.sub != sender.to_string()
				|| claims.aud != receiver.to_string()
				|| claims.subject != subject
			{
				return Err(Error::Unauthorized);
			}
		}
		_ => return Err(Error::Unauthorized),
	}
	let live_authority = require_node_authority(
		outside,
		repository,
		&tenant,
		&receiver,
		&sender,
		&subject,
		sender_tenant.as_ref(),
		registration.enabled,
		request,
	)
	.await?;
	let acting = if subject.is_empty() {
		Acting::Node
	} else {
		// A missing mapping after authentication is a denial. No trust write is
		// performed until this last admission check has passed.
		let mapping = repository
			.mapping(outside, &tenant, &receiver.node, &sender, &subject)
			.await?
			.filter(|mapping| mapping.enabled)
			.ok_or(Error::ForbiddenBecause(ForbiddenReason::NotGranted))?;
		Acting::Mapped {
			credential_id: mapping.credential_id,
			subject: subject.clone(),
		}
	};
	// Record the verified token last, after every check that can refuse the
	// request for another reason, so such a request burns no `jti`. A reuse
	// answers the same `Unauthorized` as any refusal, and a record that cannot
	// be written refuses the request (ADR 0064).
	if let Some((jti, exp)) = token
		&& !repository
			.record_token(
				outside,
				&tenant,
				&receiver.node,
				&sender.deployment,
				jti,
				exp.saturating_add(TOKEN_RECORD_GRACE_SECS),
			)
			.await?
	{
		return Err(Error::Unauthorized);
	}
	if let Some((keys_revision, keys)) = advancement {
		let advanced = if live_authority {
			repository
				.advance_keys(outside, &owner, keys_revision, registration.revision, &keys)
				.await?
		} else {
			repository
				.advance_recovery_keys(
					outside,
					&owner,
					keys_revision,
					registration.revision,
					&keys,
					&subject,
					request,
				)
				.await?
		};
		if !advanced {
			return Err(Error::Unauthorized);
		}
	}

	Ok(Admitted {
		tenant,
		receiver,
		sender,
		acting,
	})
}

/// Run only after the complete cryptographic request binding has been verified.
/// `false` means exact durable recovery, and must never authorize ordinary effects
/// or a normal trust CAS. A recovery CAS must revalidate the same proof in its transaction.
#[allow(clippy::too_many_arguments)] // Explicit verified identity and request bindings.
pub async fn require_node_authority(
	outside: &mut crate::OutsideTx,
	repository: &dyn InboundRepository,
	tenant: &TenantName,
	receiver: &NodeAddress,
	sender: &NodeAddress,
	subject: &str,
	sender_tenant: Option<&TenantName>,
	registration_enabled: bool,
	request: &RequestDigest<'_>,
) -> Result<bool> {
	let receiver_live = repository
		.node_live(outside, tenant, &receiver.node)
		.await?;
	let sender_live = match sender_tenant {
		Some(holder) => repository.node_live(outside, holder, &sender.node).await?,
		None => true,
	};
	if registration_enabled && receiver_live && sender_live {
		return Ok(true);
	}
	if repository
		.closed_node_request(outside, tenant, receiver, sender, subject, request)
		.await?
	{
		return Ok(false);
	}
	Err(Error::Unauthorized)
}

#[cfg(test)]
mod tests;
