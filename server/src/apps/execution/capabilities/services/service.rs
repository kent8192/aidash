//! Native file services adapt unchanged DTOs to shared application file workflows.
use super::contracts::*;
use crate::{
	Result, authorization::access::Access, domain::Run, registry::AgentConfig, store::Store,
};
use aidash_application::capabilities::files as application;
use serde_json::Value;
pub(crate) async fn settings(access: &mut Access, run: &Run) -> Result<AgentConfig> {
	application::settings(
		&mut crate::bootstrap::file_scope(None, access, Some(run)),
		&run.metadata(),
	)
	.await
	.map_err(Into::into)
}
pub(crate) enum Invocation {
	Page(Box<super::extraction::DrawPage>),
	Complete(Box<Envelope>),
	Pod(Box<application::DeferredPodFile>),
}

pub(crate) async fn invoke(
	store: &Store,
	access: &mut Access,
	run: &Run,
	name: &str,
	input: Value,
	key: &str,
	drawn: Option<Box<super::extraction::DrawnPage>>,
) -> Result<Invocation> {
	let mut scope = crate::bootstrap::file_scope(Some(store), access, Some(run));
	scope.drawn = drawn;
	match application::invoke(&mut scope, &run.metadata(), name, input, key).await? {
		application::Invocation::DrawPage => Ok(Invocation::Page(scope.draw.ok_or(
			crate::Error::Forbidden(aidash_domain::settlement::ForbiddenReason::Unspecified),
		)?)),
		application::Invocation::Complete(output) => {
			Ok(Invocation::Complete(Box::new(envelope(output)?)))
		}
		application::Invocation::Pod(request) => Ok(Invocation::Pod(request)),
	}
}

pub(crate) fn envelope(output: aidash_domain::capabilities::files::Envelope) -> Result<Envelope> {
	Ok(Envelope {
		operation_id: output.operation_id,
		status: output.status,
		policy_revision: output.policy_revision,
		area_id: output.area_id,
		generation: output.generation,
		revision: output.revision,
		// An empty Scratch Space search also fits SearchResult, which drops
		// the Task Layer or Space Base that supplied the result.
		result: match output.result {
			Value::Object(fields) if fields.get("read").is_some_and(Value::is_object) => {
				CapabilityResult::Pod(fields)
			}
			value => serde_json::from_value(value)?,
		},
	})
}
