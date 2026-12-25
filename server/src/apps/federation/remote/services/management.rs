//! Management use cases.
use crate::{
	Error, Result,
	authorization::{execution, identity::Actor},
	federation::{Delegation, Federation},
};
use reinhardt::injectable;
use uuid::Uuid;

use crate::apps::federation::remote::serializers::management::DelegateInput;

#[derive(Clone)]
pub struct RemoteManagement {
	runtime: Federation,
}
#[injectable(scope = "request")]
pub async fn provide(#[inject] runtime: Federation) -> RemoteManagement {
	RemoteManagement { runtime }
}
impl RemoteManagement {
	pub(crate) async fn task_delegate(
		&self,
		outside: &mut aidash_application::OutsideTx,
		actor: Actor,
		id: Uuid,
		input: DelegateInput,
	) -> Result<Delegation> {
		let Actor::Subject(identity) = actor else {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::ActorNotAllowed,
			));
		};
		execution::delegate_with_model(
			outside,
			&self.runtime,
			&identity,
			id,
			input.node_id.as_str(),
			&input.agent,
			input.task_model.as_ref(),
		)
		.await
	}
}
