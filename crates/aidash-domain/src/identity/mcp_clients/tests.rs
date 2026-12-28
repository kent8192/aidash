use super::*;
use rstest::rstest;

const ID: &str = "https://client.example/oauth/metadata.json";

fn document(extra: serde_json::Value) -> Vec<u8> {
	let mut value = serde_json::json!({
		"client_id": ID,
		"client_name": "Example Harness",
		"redirect_uris": ["http://127.0.0.1:33418/callback", "https://client.example/cb"],
	});
	value
		.as_object_mut()
		.unwrap()
		.extend(extra.as_object().unwrap().clone());
	serde_json::to_vec(&value).unwrap()
}

#[rstest]
#[case(ID, true)]
#[case("http://client.example/metadata.json", false)]
#[case("https://client.example/", false)]
#[case("https://client.example", false)]
#[case("https://user@client.example/metadata.json", false)]
#[case("https://client.example/metadata.json#frag", false)]
#[case("https://client.example/a/../metadata.json", false)]
#[case("https://client.example/./metadata.json", false)]
#[case("not a url", false)]
fn client_id_is_an_https_document_url(#[case] value: &str, #[case] ok: bool) {
	assert_eq!(client_id(value).is_ok(), ok, "{value}");
}

#[rstest]
fn reads_a_public_client_document() {
	let metadata = metadata(ID, &document(serde_json::json!({}))).unwrap();
	assert_eq!(metadata.client_name, "Example Harness");
	assert_eq!(metadata.redirect_uris.len(), 2);
}

#[rstest]
fn a_missing_name_falls_back_to_the_host() {
	let body = serde_json::to_vec(&serde_json::json!({
		"client_id": ID,
		"redirect_uris": ["http://localhost/callback"],
	}))
	.unwrap();
	assert_eq!(metadata(ID, &body).unwrap().client_name, "client.example");
}

#[rstest]
#[case(serde_json::json!({"client_id": "https://other.example/metadata.json"}))]
#[case(serde_json::json!({"token_endpoint_auth_method": "client_secret_basic"}))]
#[case(serde_json::json!({"grant_types": ["client_credentials"]}))]
#[case(serde_json::json!({"response_types": ["token"]}))]
#[case(serde_json::json!({"redirect_uris": []}))]
#[case(serde_json::json!({"redirect_uris": ["http://client.example/cb"]}))]
#[case(serde_json::json!({"redirect_uris": ["javascript:alert(1)"]}))]
#[case(serde_json::json!({"client_name": "x".repeat(101)}))]
fn refuses_documents_it_cannot_honour(#[case] change: serde_json::Value) {
	assert!(metadata(ID, &document(change)).is_err());
}

#[rstest]
fn refuses_an_oversized_document() {
	let body = vec![b' '; MAX_DOCUMENT_BYTES + 1];
	assert!(metadata(ID, &body).is_err());
}

#[rstest]
#[case("http://127.0.0.1:33418/callback", true)]
#[case("http://127.0.0.1:50000/callback", true)]
#[case("http://127.0.0.1:50000/other", false)]
#[case("http://localhost:50000/callback", false)]
#[case("https://client.example/cb", true)]
#[case("https://client.example/cb?x=1", false)]
#[case("https://evil.example/cb", false)]
fn loopback_redirects_match_on_any_port(#[case] presented: &str, #[case] ok: bool) {
	let registered = vec![
		"http://127.0.0.1:33418/callback".to_owned(),
		"https://client.example/cb".to_owned(),
	];
	assert_eq!(
		redirect_registered(&registered, presented),
		ok,
		"{presented}"
	);
}

#[rstest]
#[case(None, Refresh::Issue)]
#[case(Some(SuccessorState::Unused), Refresh::Recover)]
#[case(Some(SuccessorState::Stale), Refresh::Revoke)]
#[case(Some(SuccessorState::Used), Refresh::Revoke)]
fn refresh_recovers_a_lost_response_and_ends_a_replayed_family(
	#[case] successor: Option<SuccessorState>,
	#[case] expected: Refresh,
) {
	assert_eq!(refresh(successor), expected);
}

#[rstest]
#[case(300, 2_592_000, 7_776_000, true)]
#[case(59, 60, 60, false)]
#[case(901, 2_592_000, 7_776_000, false)]
#[case(300, 7_776_001, 7_776_000, false)]
fn lifetimes_stay_within_bounds(
	#[case] access: i64,
	#[case] idle: i64,
	#[case] absolute: i64,
	#[case] ok: bool,
) {
	assert_eq!(Lifetimes::new(access, idle, absolute).is_ok(), ok);
	assert_eq!(
		Lifetimes::default(),
		Lifetimes::new(300, 2_592_000, 7_776_000).unwrap()
	);
}
