use super::*;
use crate::capabilities::pod::tests::{Runtime, context};
use crate::ports::capabilities::execution_pod::EgressCredential;
use std::sync::Arc;

#[tokio::test]
async fn a_preview_starts_in_the_pod_with_the_run_credential() {
	let runtime = Arc::new(Runtime::default());
	let preview = Uuid::from_u128(5);
	let run = Uuid::from_u128(9);
	let host = crate::OutsideTx::with_owner(crate::OutsideTx::with_root(
		|_| {},
		async |outside| {
			start(
				outside,
				&context(runtime.clone()),
				preview,
				run,
				"npm run dev",
				8080,
				"shared".into(),
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(host, "10.0.0.7");
	assert_eq!(runtime.calls(), ["ensure", "preview_start"]);
	let request = runtime.previews.lock().unwrap()[0].clone();
	assert_eq!(request.operation_id, preview.to_string());
	assert_eq!(request.run_id, run.to_string());
	assert_eq!(request.code, "npm run dev");
	assert_eq!(request.port, 8080);
	assert_eq!(
		request.proxy_credential,
		Some(EgressCredential("run-credential".into()))
	);
}
