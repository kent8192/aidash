//! Management HTTP endpoints.
use crate::http::json::Json;
use crate::{
	apps::registry::serializers::contracts::ReferenceRevocationsQuery,
	authorization::identity::Actor,
	registry::{EntityRef, Entry, Search},
};
use reinhardt::Depends;
use reinhardt::Path;
use reinhardt::Query;
use reinhardt::Request;
use reinhardt::Response;
use reinhardt::http::ViewResult;
use reinhardt::{get, post};

use crate::apps::registry::services::management::RegistryManagement;

#[get("/api/registry", name = "registry-list", auth = "protected")]
pub async fn registry_list(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Query(search): Query<Search>,
) -> ViewResult<Response> {
	crate::http::response(service.registry_list(actor, search).await)
}

#[get(
	"/api/registry/{id}/{version}",
	name = "registry-get",
	auth = "protected"
)]
pub async fn registry_get(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Path((id, version)): Path<(String, String)>,
) -> ViewResult<Response> {
	crate::http::response(service.registry_get(actor, (id, version)).await)
}

#[get(
	"/api/registry/versions",
	name = "registry-versions",
	auth = "protected"
)]
pub async fn registry_versions(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Query(page): Query<crate::apps::registry::serializers::contracts::VersionPage>,
) -> ViewResult<Response> {
	crate::http::json(service.registry_versions(actor, page).await)
}

#[get(
	"/api/registry/{id}/{version}/reference-revocations",
	name = "registry-source-revocations",
	auth = "protected"
)]
pub async fn source_revocations(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Path((id, version)): Path<(String, String)>,
	Query(query): Query<ReferenceRevocationsQuery>,
) -> ViewResult<Response> {
	crate::http::json(
		service
			.source_revocations(actor, EntityRef { id, version }, query.node)
			.await,
	)
}

#[post("/api/registry", name = "registry-create", auth = "protected")]
pub async fn registry_create(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	request: Request,
	Json(entry): Json<Entry>,
) -> ViewResult<Response> {
	crate::http::json(
		service
			.registry_create(actor, request.headers.clone(), entry)
			.await,
	)
}

#[post(
	"/api/registry/playbooks/import",
	name = "registry-playbook-import",
	auth = "protected"
)]
pub async fn import_playbook(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Json(file): Json<crate::apps::registry::serializers::contracts::PlaybookFile>,
) -> ViewResult<Response> {
	crate::http::json(service.import_playbook(actor, file).await)
}

#[post(
	"/api/registry/mcp-tool-hint",
	name = "registry-mcp-tool-hint",
	auth = "protected"
)]
pub async fn mcp_tool_hint(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Json(request): Json<crate::apps::registry::serializers::contracts::McpToolHintRequest>,
) -> ViewResult<Response> {
	crate::http::json(service.mcp_tool_hint(actor, request).await)
}

#[post(
	"/api/agent-plugins/import",
	name = "agent-plugin-import",
	auth = "protected"
)]
pub async fn agent_plugin_import(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Json(request): Json<
		crate::apps::registry::serializers::agent_plugin_import::PluginImportRequest,
	>,
) -> ViewResult<Response> {
	crate::http::json(service.agent_plugin_import(actor, request).await)
}

#[post(
	"/api/agent-plugins/tools",
	name = "agent-plugin-tools",
	auth = "protected"
)]
pub async fn agent_plugin_tools(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Json(request): Json<
		crate::apps::registry::serializers::agent_plugin_import::PluginToolsRequest,
	>,
) -> ViewResult<Response> {
	crate::http::json(service.agent_plugin_tools(actor, request).await)
}

#[post("/api/skills/import", name = "skill-import", auth = "protected")]
pub async fn skill_import(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Json(request): Json<crate::skill_import::ImportRequest>,
) -> ViewResult<Response> {
	crate::http::json(service.skill_import(actor, request).await)
}

#[get(
	"/api/registry/{id}/{version}/secret-readiness",
	name = "registry-secret-readiness",
	auth = "protected"
)]
pub async fn secret_readiness(
	#[inject] service: Depends<RegistryManagement>,
	#[inject] actor: Actor,
	Path((id, version)): Path<(String, String)>,
) -> ViewResult<Response> {
	crate::http::json(service.secret_readiness(actor, (id, version)).await)
}
