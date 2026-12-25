//! Authenticate wire inputs and compose the portable allowance use cases.
use super::{
	Purpose, Reserved,
	dispatch::{self, FinalizeInput, Input},
};
use crate::{Result, federation::Federation};
use aidash_application::federation::inbound::Admitted;
use aidash_application::generation::protocol;

pub(crate) async fn reserve(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	input: Input,
) -> Result<Vec<Reserved>> {
	let source = &admitted.sender.to_string();
	protocol::reserve(
		outside,
		&crate::bootstrap::generation_protocol_receiver(&f, admitted.receiver.node.clone()),
		source,
		input,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn verify(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	input: Input,
) -> Result<bool> {
	let source = &admitted.sender.to_string();
	let scope = f
		.store
		.remote_tenancy(outside, input.usage.admission_id, input.usage.grant_id)
		.await?;
	protocol::verify(
		outside,
		&crate::bootstrap::generation_protocol_receiver(&f, admitted.receiver.node.clone()),
		&crate::bootstrap::generation_protocol_repository(&f.store),
		&crate::bootstrap::generation_dispatch_repository(&f.store, scope),
		source,
		input,
	)
	.await
	.map_err(Into::into)
}
pub(crate) async fn finalize(
	outside: &mut aidash_application::OutsideTx,
	f: Federation,
	admitted: Admitted,
	input: FinalizeInput,
) -> Result<bool> {
	let source = &admitted.sender.to_string();
	let scope = f
		.store
		.remote_tenancy(outside, input.usage.admission_id, input.usage.grant_id)
		.await?;
	protocol::finalize(
		&crate::bootstrap::generation_settlement_repository(&f.store, scope),
		source,
		input,
	)
	.await
	.map_err(Into::into)
}

pub(crate) struct Reservation {
	pub f: Federation,
	pub input: Input,
}
impl Reservation {
	pub(crate) async fn settle(
		self,
		outside: &mut aidash_application::OutsideTx,
		response: &crate::provider::ModelResponse,
	) -> Result<()> {
		let reported = aidash_domain::generation::inference::complete_reported_usage(response);
		dispatch::finish(
			outside,
			&self.f,
			&self.input,
			super::Finalization::Settled { reported },
		)
		.await
	}
	/// An admitted dispatch cannot abort; settle it with unknown usage.
	pub(crate) async fn abort(self, outside: &mut aidash_application::OutsideTx) -> Result<()> {
		dispatch::finish(
			outside,
			&self.f,
			&self.input,
			super::Finalization::Settled { reported: None },
		)
		.await
	}
}

/// The caller has suspended its Access before entering this function.
pub(crate) async fn admit(
	outside: &mut aidash_application::OutsideTx,
	f: &Federation,
	run: &crate::domain::Run,
	attempt: uuid::Uuid,
	purpose: Purpose,
	input_digest: String,
) -> Result<Reservation> {
	let scope = f.store.run_tenancy(outside, run.id).await?;
	let input = protocol::admit(
		outside,
		&crate::bootstrap::generation_protocol_authority(f),
		&crate::bootstrap::generation_protocol_repository(&f.store),
		&crate::bootstrap::generation_dispatch_repository(&f.store, scope),
		&crate::bootstrap::generation_dispatch_settlement(f),
		protocol::Admission {
			run,
			attempt,
			purpose,
			input_digest,
		},
	)
	.await?;
	Ok(Reservation {
		f: f.clone(),
		input,
	})
}
