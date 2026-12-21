//! Only the two policy questions are reusable. Apply the path and closure
//! rules on every read and leave producer visibility to the caller.
use super::{Access, Decision, Evaluation, Resource};
use crate::Result;
use aidash_application::authorization::lease;
use aidash_domain::{
	drive::Authority,
	identity::tenant_administration::{NODE_ADMINISTER, NODE_USE},
};
use std::sync::Arc;

pub(super) struct NodeChecks {
	administer: Vec<(Evaluation, Decision)>,
	use_node: Vec<(Evaluation, Decision)>,
}

/// Only this module can attest that the requested file passed the Drive rules.
pub(super) struct VisibleChecks<'a>(&'a NodeChecks);

impl<'a> VisibleChecks<'a> {
	pub(super) fn records(&self) -> [&'a [(Evaluation, Decision)]; 2] {
		[&self.0.administer, &self.0.use_node]
	}
}

impl Access {
	pub(crate) async fn drive_source_readable(
		&mut self,
		node: &Resource,
		closed: bool,
		path: &str,
	) -> Result<bool> {
		// Neither the resource ID nor the policy revision alone identifies an
		// evaluation. Include the actual Node attributes and delegated context.
		// WalkSources is additionally bound to the Tenant and lock epoch.
		let key = (self.read_lookups.walking() && !self.checking_reads.is_idle()).then(|| {
			serde_json::json!([
				node,
				self.authority_context(),
				self.identity.credential_id,
				self.node,
				self.inherited_lease,
				self.read_run,
				self.read_grant,
				self.audit_class(NODE_ADMINISTER).0,
				self.audit,
				self.durable_audit
			])
			.to_string()
		});
		let previous = key
			.as_ref()
			.and_then(|key| self.drive_checks().get(key).cloned());
		let reused = previous.is_some();
		let checks = match previous {
			Some(checks) => checks,
			None => {
				self.require_live_subjects().await?;
				let scope = crate::bootstrap::run_visibility_scope(self);
				Arc::new(NodeChecks {
					administer: lease::evaluate(&scope, node, NODE_ADMINISTER),
					use_node: lease::evaluate(&scope, node, NODE_USE),
				})
			}
		};
		let authority = Authority {
			person: &self.identity.subject,
			administrator: checks.administer.iter().all(|(_, d)| d.allowed),
			may_request_work: checks.use_node.iter().all(|(_, d)| d.allowed),
		};
		let visible = authority.reads(closed, path);
		if visible && key.is_some() {
			self.record_auxiliary(VisibleChecks(&checks), reused)
				.await?;
		} else {
			self.record(&checks.administer).await?;
			self.record(&checks.use_node).await?;
		}
		if let Some(key) = key
			&& visible
			&& !reused
		{
			self.drive_checks().insert(key, checks);
		}
		Ok(visible)
	}
}
