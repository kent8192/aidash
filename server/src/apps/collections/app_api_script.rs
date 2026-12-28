//! App API operations beyond Records and Aidash data (`POST /api/app`, #1657
//! d12-d24): Script tools, Duty events, single model questions, Agents and logs.
//! Every one checks what the caller's version declares and the caller's Node,
//! then acts with the authority of the person behind the caller.

pub mod agents;
pub mod events;
pub mod logs;
pub mod model;
pub mod tools;

use super::aidash_data::audit_refusal;
use super::repository::{WriteKey, request_keys::RequestKey};
use crate::apps::identity::services::run_inputs::record_reads;
use crate::apps::registry::services::script_calls::run_metadata;
use crate::authorization::{access::Access, identity::SubjectIdentity};
use crate::federation::Federation;
use crate::{Error, Result};
use aidash_domain::app_api::{AppApiErrorCode, AppCallerKind, AppCallerScope};
use aidash_domain::digest::{Sha256Writer, write_canonical_value};
use aidash_domain::nodes::NodeName;
use aidash_domain::provenance::{Content, ContentKind};
use async_graphql::ErrorExtensions;
use serde_json::Value;
use uuid::Uuid;

/// A GraphQL error whose `extensions.code` names the kind of failure.
pub fn gql_error(error: Error) -> async_graphql::Error {
	let code = match &error {
		Error::Unauthorized | Error::CredentialUnauthorized(_) => AppApiErrorCode::Unauthorized,
		Error::ForbiddenBecause(_) | Error::CredentialForbidden(_) | Error::AuthorityRefused(_) => {
			AppApiErrorCode::Forbidden
		}
		Error::NotFound(_) => AppApiErrorCode::NotFound,
		Error::Conflict(_) => AppApiErrorCode::Conflict,
		Error::BudgetExhausted { .. } => AppApiErrorCode::BudgetExhausted,
		Error::Refused(_) | Error::ToolRefused(_) => AppApiErrorCode::Refused,
		Error::Unprocessable(_) => AppApiErrorCode::Unprocessable,
		Error::Invalid(_) | Error::InvalidDocument(_) => AppApiErrorCode::Invalid,
		Error::Unavailable(_) => AppApiErrorCode::Unavailable,
		_ => AppApiErrorCode::Internal,
	};
	async_graphql::Error::new(error.to_string()).extend_with(|_, ext| {
		ext.set("code", code.as_str());
	})
}

/// Inline Router and Watcher code only reads Records and calls the tools its
/// Duty lists (#1657 d23).
fn refuse_inline(scope: &AppCallerScope, what: &str) -> Result<()> {
	if scope.caller_kind == AppCallerKind::InlineScript {
		return Err(Error::Invalid(format!(
			"an inline script may not {what}; call an approved Script tool instead"
		)));
	}
	Ok(())
}

/// The caller's version does not declare what it asks for, so nobody approved it.
const UNDECLARED: Error =
	Error::ForbiddenBecause(aidash_domain::ForbiddenReason::CapabilityUnapproved);

/// Records in the read audit that the caller asked for what its version does not
/// declare, as Records, Aidash data and notices do.
async fn audited(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	identity: &SubjectIdentity,
	scope: &AppCallerScope,
	(kind, node): (&str, &str),
	declared: Result<()>,
) -> Result<()> {
	if declared.as_ref().is_err_and(Error::is_forbidden) {
		audit_refusal(
			outside,
			&f.store,
			identity,
			scope.app_version_id,
			(kind, node),
			"undeclared_effect",
		)
		.await;
	}
	declared
}

pub(super) fn node_of(scope: &AppCallerScope, raw: &str) -> Result<NodeName> {
	let node = NodeName::parse(raw)?;
	scope.require_node(&node)?;
	Ok(node)
}

/// The same caller and key always give the same ID, whoever else uses the key.
/// A subject is a name within its Tenant only.
fn keyed_id(
	kind: &str,
	scope: &AppCallerScope,
	(tenant, subject): (&str, &str),
	parts: &[&str],
) -> Uuid {
	let caller = match (scope.invocation_id, scope.run_id) {
		(Some(invocation), _) => format!("invocation:{invocation}"),
		(None, Some(run)) => format!("run:{run}"),
		(None, None) => format!("subject:{subject}"),
	};
	id_of(kind, tenant, &caller, scope, parts)
}

/// The ID of the notice a key names. The key belongs to its recipient and to the
/// Duty that sends, not to one script call: the Duty's next firing finds the
/// notice an earlier one sent (#1868 d15).
pub(super) fn notice_id(
	scope: &AppCallerScope,
	tenant: &str,
	recipient: &str,
	key: &str,
) -> Result<Uuid> {
	check_key(key)?;
	let sender = match (scope.duty_id, scope.run_id) {
		(Some(duty), _) => format!("duty:{duty}"),
		(None, Some(run)) => format!("run:{run}"),
		(None, None) => "person".to_owned(),
	};
	Ok(id_of("notice", tenant, &sender, scope, &[recipient, key]))
}

fn check_key(key: &str) -> Result<()> {
	if key.trim().is_empty() || key.contains('\0') || key.len() > 256 {
		return Err(Error::Invalid(
			"an idempotency key must be 1..=256 bytes without NUL".into(),
		));
	}
	Ok(())
}

fn id_of(kind: &str, tenant: &str, caller: &str, scope: &AppCallerScope, parts: &[&str]) -> Uuid {
	// A person uses many apps, and each may pick the same key. One Placement
	// keeps its keys when its app is updated.
	let app = scope.app.as_ref().map_or("", |app| app.id.as_str());
	let placement = scope
		.placement
		.as_ref()
		.and_then(|placement| placement.placement_id())
		.map(|id| id.to_string())
		.unwrap_or_default();
	let mut name = vec![];
	for part in ["aidash-app-api", tenant, kind, caller, app, &placement]
		.iter()
		.chain(parts)
	{
		name.extend((part.len() as u64).to_be_bytes());
		name.extend(part.as_bytes());
	}
	Uuid::new_v5(&Uuid::NAMESPACE_OID, &name)
}

/// The key of a request that happens once for its caller and Node. The same key
/// with another `request` is refused.
fn request_key(
	kind: &str,
	scope: &AppCallerScope,
	identity: &SubjectIdentity,
	target: &[&str],
	key: &str,
	request: &Value,
) -> Result<RequestKey> {
	check_key(key)?;
	let mut digest = Sha256Writer::new();
	write_canonical_value(&mut digest, request)?;
	Ok(RequestKey {
		id: keyed_id(
			kind,
			scope,
			(&identity.tenant, &identity.subject),
			&[target, &[key]].concat(),
		),
		digest: digest.finish_prefixed(),
	})
}

/// Makes what the Run `child` returned a source of the calling Run. Whoever
/// loses access to what the child read then loses the caller's copy too.
async fn record_child_read(access: &mut Access, scope: &AppCallerScope, child: Uuid) -> Result<()> {
	let Some(reader) = scope.run_id.filter(|reader| *reader != child) else {
		return Ok(());
	};
	let thread = run_metadata(access, child)
		.await?
		.ok_or_else(|| Error::NotFound(format!("Run {child}")))?
		.thread_id;
	record_reads(
		access.tx.as_mut(),
		reader,
		thread,
		&[Content::new(ContentKind::Run, child)],
	)
	.await
}

/// The key of a Record write. It belongs to one caller, operation, Node and
/// Collection, like the keys of events and Agent requests. `request` is all that
/// the caller asked for: the same key with another request is refused.
pub(super) fn record_write_key(
	scope: &AppCallerScope,
	identity: &SubjectIdentity,
	operation: &str,
	node: &str,
	collection: Uuid,
	key: &str,
	request: &Value,
) -> Result<WriteKey> {
	let node = node_of(scope, node)?;
	let RequestKey { id, digest } = request_key(
		"record",
		scope,
		identity,
		&[operation, node.as_str(), &collection.to_string()],
		key,
		request,
	)?;
	Ok(WriteKey::new(id, digest))
}

#[cfg(test)]
mod tests;
