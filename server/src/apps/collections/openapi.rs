//! OpenAPI registration for the App API GraphQL and Drive content endpoints (#1655, #1866).
use super::{drive_content, graphql};
use crate::{Result, config::openapi::Contracts};
use reinhardt::rest::openapi::OpenApiSchema;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[schemars(rename = "AppGraphqlRequest")]
pub struct GraphqlRequest {
	pub query: String,
	#[serde(default, rename = "operationName")]
	pub operation_name: Option<String>,
	#[serde(default)]
	pub variables: Option<Value>,
	#[serde(default)]
	pub extensions: Option<Value>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "AppGraphqlResponse")]
pub struct GraphqlResponse {
	pub data: Value,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub errors: Vec<Value>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub extensions: Option<Value>,
}

pub(crate) fn register(contracts: &mut Contracts, document: &mut OpenApiSchema) -> Result<()> {
	let json = "application/json";
	contracts.request::<_, GraphqlRequest>(document, graphql::graphql)?;
	contracts.response::<_, GraphqlResponse>(document, graphql::graphql, 200, json)?;
	contracts
		.query::<_, drive_content::AppDriveContentQuery>(document, drive_content::drive_content)?;
	contracts.binary_response(
		document,
		drive_content::drive_content,
		200,
		"application/octet-stream",
	)?;
	contracts.binary_response(
		document,
		drive_content::drive_content,
		206,
		"application/octet-stream",
	)?;
	Ok(())
}
