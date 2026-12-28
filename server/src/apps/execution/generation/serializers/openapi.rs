//! OpenAPI payload contracts for native endpoints.
use super::super::views;
use crate::apps::execution::generation::serializers::contracts::Assignment as GenerationAssignment;
use crate::apps::execution::generation::serializers::contracts::Request as GenerationRequest;
use crate::apps::execution::generation::serializers::lifecycle::Control as GenerationControl;
use crate::apps::execution::generation::serializers::lifecycle::History as GenerationHistory;
use crate::apps::execution::generation::serializers::policy::Policy as GenerationPolicy;
use crate::apps::execution::generation::serializers::policy::Spec as GenerationSpec;
use crate::apps::execution::generation::serializers::requests::AssignInput as GenerationAssignInput;
use crate::apps::execution::generation::serializers::requests::PolicyUpdate as GenerationPolicyUpdate;
use crate::apps::execution::generation::serializers::requests::Usage as GenerationUsage;
use crate::{Result, config::openapi::Contracts};
use reinhardt::rest::openapi::OpenApiSchema;

pub(crate) fn register(contracts: &mut Contracts, document: &mut OpenApiSchema) -> Result<()> {
	contracts.json_ok::<_, GenerationPolicy>(document, views::requests::set_policy)?;
	contracts.request::<_, GenerationPolicyUpdate>(document, views::requests::set_policy)?;
	contracts.path(document, views::requests::set_policy, &["String", "String"])?;
	contracts.json_ok::<_, Vec<GenerationPolicy>>(document, views::requests::policies)?;
	contracts.path(document, views::requests::policies, &["String"])?;
	contracts.json_ok::<_, GenerationAssignment>(document, views::requests::assign)?;
	contracts.request::<_, GenerationAssignInput>(document, views::requests::assign)?;
	contracts.path(document, views::requests::assign, &["String", "Uuid"])?;
	contracts.json_ok::<_, Vec<GenerationRequest>>(document, views::requests::requests)?;
	contracts.path(document, views::requests::requests, &["String"])?;
	contracts.json_ok::<_, GenerationRequest>(document, views::requests::control)?;
	contracts.request::<_, GenerationControl>(document, views::requests::control)?;
	contracts.path(document, views::requests::control, &["String", "Uuid"])?;
	contracts.json_ok::<_, Vec<GenerationHistory>>(document, views::requests::history)?;
	contracts.path(document, views::requests::history, &["String", "Uuid"])?;
	contracts.json_ok::<_, GenerationUsage>(document, views::requests::usage)?;
	contracts.path(document, views::requests::usage, &["String", "Uuid"])?;
	contracts.json_ok::<_, GenerationSpec>(document, views::requests::spec)?;
	contracts.path(document, views::requests::spec, &["String", "Uuid"])?;
	contracts
		.json_ok::<_, crate::generation::foreign::Prepared>(document, views::foreign::request)?;
	contracts.request::<_, crate::generation::foreign::Input>(document, views::foreign::request)?;
	contracts.path(document, views::foreign::request, &["Uuid"])?;
	contracts.json_ok::<_, bool>(document, views::foreign::cancel)?;
	contracts.path(document, views::foreign::cancel, &["Uuid", "Uuid"])?;
	Ok(())
}
