//! HTTP conversion for the current management contract.
use uuid::Uuid;

#[reinhardt::get(
	"/api/executions/{id}/semantic",
	name = "remote-semantic-execution-provenance",
	auth = "protected"
)]
pub async fn run_receipt(
	#[inject] runtime: crate::federation::Federation,
	#[inject] actor: crate::authorization::identity::Actor,
	reinhardt::Path(id): reinhardt::Path<Uuid>,
) -> reinhardt::http::ViewResult<reinhardt::Response> {
	crate::http::json(
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				crate::semantic::remote::status::run_receipt(outside, runtime, actor, id).await
			},
		))
		.await,
	)
}
