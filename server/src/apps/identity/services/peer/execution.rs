//! Native peer preflight adapts the caller's existing transaction to application policy.
pub(crate) use crate::apps::identity::serializers::peer_execution::{InspectInput, Inspection};
use crate::{Result, authorization::access::Access, federation::Federation};
use aidash_application::federation::inbound::Admitted;
use reinhardt::injectable;
pub(crate) async fn inspect_in(
	f: &Federation,
	access: &mut Access,
	receiver: &aidash_domain::nodes::NodeName,
	node: &str,
	input: &InspectInput,
) -> Result<Inspection> {
	aidash_application::authorization::peer::execution::inspect(
		&mut crate::bootstrap::peer_inspection_scope(f, access, receiver.clone()),
		node,
		input,
	)
	.await
	.map_err(Into::into)
}
#[derive(Clone)]
pub struct PeerExecution {
	pub(crate) runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide_execution(#[inject] runtime: Federation) -> PeerExecution {
	PeerExecution { runtime }
}
impl PeerExecution {
	pub(crate) async fn inspect(
		&self,
		admitted: Admitted,
		input: InspectInput,
	) -> Result<Inspection> {
		let f = self.runtime.clone();
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async move |outside| {
				let (runtime, admitted_for_work) = (f.clone(), admitted.clone());
				super::with_access(outside, &f, &admitted, false, move |access, _within| {
					Box::pin(async move {
						inspect_in(
							&runtime,
							access,
							&admitted_for_work.receiver.node,
							&admitted_for_work.sender.to_string(),
							&input,
						)
						.await
					})
				})
				.await
			},
		))
		.await
	}
}
