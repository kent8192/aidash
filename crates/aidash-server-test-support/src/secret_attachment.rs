//! Start the normal attachment listener and route a certified gateway to it.
use aidash_integrations::egress::{
	GatewaySettings, TestUpstreams,
	attachment::{Forwarder, ServerAddress},
};
use aidash_server::federation::Federation;
use std::path::Path;
use tokio::{net::TcpListener, task::JoinHandle};

pub async fn listen(
	database: &str,
	server: Federation,
	upstreams: &TestUpstreams,
) -> (GatewaySettings, JoinHandle<()>) {
	let sql = reqwest::Url::parse(database).unwrap();
	let path = sql
		.query_pairs()
		.find(|(key, _)| key == "sslcert")
		.unwrap()
		.1
		.into_owned();
	let material = Path::new(&path).parent().unwrap().parent().unwrap();
	let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
	let port = socket.local_addr().unwrap().port();
	let task = tokio::spawn(aidash_server::bootstrap::serve_secret_attachment(
		socket,
		material.join("server"),
		server,
		serde_json::from_value(serde_json::json!({})).unwrap(),
		vec![],
		Forwarder::with_test_upstreams(upstreams).unwrap(),
	));
	(
		GatewaySettings {
			attacher: ServerAddress {
				directory: material.join("egress-gateway"),
				connect_host: Some("127.0.0.1".into()),
				port,
			},
			..Default::default()
		},
		task,
	)
}
