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
