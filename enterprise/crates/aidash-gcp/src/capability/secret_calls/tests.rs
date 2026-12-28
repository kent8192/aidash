use super::*;

#[test]
fn the_forward_base_is_the_bare_service_uri() {
	assert_eq!(
		forward_base("https://broker.run.app").unwrap().as_str(),
		"https://broker.run.app/v1/forward"
	);
	assert_eq!(
		forward_base("https://broker.run.app/").unwrap().as_str(),
		"https://broker.run.app/v1/forward"
	);
	assert_eq!(
		forward_base("http://127.0.0.1:8080").unwrap().as_str(),
		"http://127.0.0.1:8080/v1/forward"
	);
	for invalid in [
		"http://broker.run.app",
		"https://broker.run.app/api",
		"https://user@broker.run.app",
		"https://broker.run.app?x=1",
		"not a url",
	] {
		assert!(forward_base(invalid).is_err(), "{invalid}");
	}
}
