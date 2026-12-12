//! The Web request Binding and its portable argument contract.
use aidash_domain::{
	registry::Entry,
	tool::{preinstalled::*, providers::core_descriptor},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
	pub method: String,
	pub url: String,
	pub body: Option<String>,
}

pub fn origin(arguments: &serde_json::Value) -> Option<String> {
	let url = url::Url::parse(arguments["url"].as_str()?).ok()?;
	matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

/// What a Run grant for a Web request covers: one method to one origin, so
/// approving a POST never also approves a DELETE to the same origin.
pub fn grant_scope(arguments: &serde_json::Value) -> Option<String> {
	let method = arguments["method"].as_str()?.trim();
	if method.is_empty() {
		return None;
	}
	Some(format!(
		"{} {}",
		method.to_ascii_uppercase(),
		origin(arguments)?
	))
}

pub fn definition(node: &str) -> crate::Result<Entry> {
	Ok(Entry {
		id: WEB_REQUEST_ID.into(),
		version: "1.0.0".into(),
		kind: "tool".into(),
		name: [("en".into(), "Web request".into())].into(),
		description: [("en".into(), "Make a credential-free HTTP request to a public address. GET and HEAD are reads. Other methods need approval. The response includes a stored file reference.".into())].into(),
		tags: vec!["preinstalled".into()],
		languages: vec![],
		capabilities: vec![WEB_REQUEST_OPERATION.into()],
		schema: json!({
			"type":"object",
			"required":["method","url"],
			"properties":{"method":{"type":"string"},"url":{"type":"string"},"body":{"type":"string"}},
			"additionalProperties":false
		}),
		config: serde_json::to_value(core_descriptor(node, WEB_REQUEST_OPERATION)?)?,
		binding_normalization: None,
		installation: None,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_grant_scope_names_the_method_and_the_origin() {
		let post = json!({"method":"post","url":"https://api.example.com/items"});
		let delete = json!({"method":"DELETE","url":"https://api.example.com/items/1"});
		assert_eq!(
			grant_scope(&post).as_deref(),
			Some("POST https://api.example.com")
		);
		assert_ne!(grant_scope(&post), grant_scope(&delete));
		assert_eq!(
			grant_scope(&json!({"method":"","url":"https://a.example"})),
			None
		);
		assert_eq!(
			grant_scope(&json!({"method":"GET","url":"file:///etc"})),
			None
		);
	}
}
