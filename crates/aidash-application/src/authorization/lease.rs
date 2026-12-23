//! Current authority evaluation and immutable resource attributes are shared across all entry points.
use crate::{Result, ports::authorization::lease::AuthorizationLease};
use aidash_domain::policy::{Decision, Evaluation, Resource};
use serde_json::Value;
pub fn resource(
	tenant: &str,
	context: &Value,
	kind: &str,
	id: &str,
	mut attributes: Value,
) -> Resource {
	if let (Some(attributes), Some(context)) = (attributes.as_object_mut(), context.as_object()) {
		for (key, value) in context {
			attributes
				.entry(key.clone())
				.or_insert_with(|| value.clone());
		}
	}
	Resource {
		tenant: tenant.into(),
		kind: kind.into(),
		id: id.into(),
		attributes,
	}
}
pub async fn decide(
	scope: &mut dyn AuthorizationLease,
	resource: &Resource,
	action: &str,
) -> Result<bool> {
	let records = evaluate(scope, resource, action);
	scope.record(&records).await?;
	Ok(records.iter().all(|(_, decision)| decision.allowed))
}

/// Evaluate the full subject chain for a compound check. The caller records
/// the results with the audit semantics of the operation that uses them.
#[must_use]
pub fn evaluate(
	scope: &dyn AuthorizationLease,
	resource: &Resource,
	action: &str,
) -> Vec<(Evaluation, Decision)> {
	let mut records = Vec::with_capacity(scope.subjects().len());
	for subject in scope.subjects() {
		let input = Evaluation {
			subject: subject.clone(),
			action: action.into(),
			resource: resource.clone(),
			environment: scope.environment().clone(),
		};
		let mut decision = scope.snapshot().bundle.evaluate(&input);
		decision.revision = scope.snapshot().revision;
		records.push((input, decision));
	}
	records
}
#[cfg(test)]
mod tests;
