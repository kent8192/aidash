use super::*;

#[test]
fn requires_tls_and_refuses_url_credentials_without_disclosing_them() {
	for url in [
		"nats://localhost:4222",
		"tls://localhost:4222?workload_dir=relative",
		"tls://localhost:4222?password=secret",
		"tls://localhost:4222?workload_dir=/tmp&workload_dir=/tmp",
		"tls://user:secret@localhost:4222",
		"tls://secret@localhost:4222",
	] {
		assert!(validate_address(url).is_err());
		let message = options(url, ConnectOptions::new()).unwrap_err().to_string();
		assert!(!message.contains("secret"));
	}
	assert!(verified_address("tls://nats:4222").is_ok());
	assert!(
		(Duration::from_secs(2400)..=Duration::from_secs(3300)).contains(&connection_lifetime())
	);
}

#[test]
fn certificate_directory_is_removed_from_the_broker_address() {
	let (address, directory) =
		verified_address("tls://nats:4222?workload_dir=%2Ftmp%2Fworkload").unwrap();
	assert_eq!(address.as_str(), "tls://nats:4222");
	assert_eq!(directory, std::path::Path::new("/tmp/workload"));
}
