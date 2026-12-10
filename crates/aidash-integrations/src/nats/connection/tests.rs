use super::*;

#[test]
fn requires_tls_and_refuses_url_credentials_without_disclosing_them() {
	for url in [
		"nats://localhost:4222",
		"tls://user:secret@localhost:4222",
		"tls://secret@localhost:4222",
	] {
		let message = options(url, ConnectOptions::new()).unwrap_err().to_string();
		assert!(!message.contains("secret"));
	}
	assert!(options("tls://nats:4222", ConnectOptions::new()).is_ok());
	assert!(
		(Duration::from_secs(2400)..=Duration::from_secs(3300)).contains(&connection_lifetime())
	);
}
