use super::*;

fn resource_metadata(url: &str) -> Option<Url> {
	Some(Url::parse(url).unwrap())
}

#[test]
fn a_bearer_challenge_carries_resource_metadata_and_scope() {
	assert_eq!(
		parse_challenge(
			401,
			Some(
				r#"Bearer realm="mcp", resource_metadata="https://as.example/.well-known/oauth-protected-resource/mcp", scope="files:read files:write""#
			)
		),
		Challenge::Unauthorized {
			resource_metadata: resource_metadata(
				"https://as.example/.well-known/oauth-protected-resource/mcp"
			),
			scope: Some("files:read files:write".into()),
		}
	);
}

#[test]
fn quoted_commas_and_escaped_quotes_stay_in_one_parameter() {
	assert_eq!(
		parse_challenge(
			403,
			Some(r#"Bearer realm="one, two", error="insufficient_scope", scope="files:\"read\"""#)
		),
		Challenge::InsufficientScope {
			scope: Some(r#"files:"read""#.into()),
		}
	);
}
