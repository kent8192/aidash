//! Dedicated Redis for cache and outage tests.
use reinhardt::test::testcontainers::{
	ContainerAsync, GenericImage,
	core::{IntoContainerPort, WaitFor},
	runners::AsyncRunner,
};

/// Keep the handle alive until the last client finishes.
pub async fn start_redis() -> (ContainerAsync<GenericImage>, String) {
	let container = crate::container_owner::owned_image(
		GenericImage::new("redis", "8.0.0")
			.with_exposed_port(6379.tcp())
			.with_wait_for(WaitFor::message_on_stdout("Ready to accept connections")),
	)
	.start()
	.await
	.expect("start local redis:8.0.0 container");
	let port = container
		.get_host_port_ipv4(6379)
		.await
		.expect("redis host port");
	(container, format!("redis://127.0.0.1:{port}"))
}
