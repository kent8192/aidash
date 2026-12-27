#!/usr/bin/env python3
"""Project saved native routes and OpenAPI into the reviewed Bruno catalog.

No command is launched. Registered routes own inclusion; native OpenAPI owns
payloads. Reviewed metadata supplies only names/provenance for scenario dispatch.
Expected HTTP statuses and authority remain independently authored in Bruno.
"""

import argparse
from copy import deepcopy
import json
from pathlib import Path
import re

METHODS = {"GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"}
METHOD_PATTERN = "(?:GET|HEAD|POST|PUT|PATCH|DELETE|OPTIONS)"
ROUTE = re.compile(
    rf"^(/\S*)\s+({METHOD_PATTERN}(?:,\s*{METHOD_PATTERN})*)\s+(\S+)\s+(\S+)\s*$"
)
NODE_PATH = "/api/tenants/{tenant}/nodes/{node}"
DRIVE_PATH = "/api/nodes/{node}/drive"
DRIVE_SOURCE = "server/src/apps/drives/views.rs"
EXECUTION_SCOPE_SOURCE = "server/src/apps/execution/capabilities/views/management.rs"
CAPACITY_SOURCE = "server/src/apps/execution/capabilities/views/capacity.rs"
REGISTRATION_KEYS = NODE_PATH + "/registration-keys"
# Only reviewed dispatch metadata for source-defined additions.
# These entries cannot include a route absent from the saved native inventory.
MEMORY_SOURCE = "server/src/apps/knowledge/views/memory.rs"
MEMORY_TYPED = {
    ("GET", "/api/memory/grants"): ("memory-grants-list", MEMORY_SOURCE),
    ("POST", "/api/memory/grants/{grant}/unshare"): ("memory-grant-unshare", MEMORY_SOURCE),
    ("POST", "/api/threads/{thread}/memory/promotions"): ("memory-promotion-create", MEMORY_SOURCE),
    ("POST", "/api/threads/{thread}/memory/promotions/preview"): ("memory-promotion-preview", MEMORY_SOURCE),
    ("GET", "/api/memory/reconciliation/supersessions"): ("memory-reconciliation-supersessions-list", MEMORY_SOURCE),
    ("POST", "/api/memory/reconciliation/supersessions/{supersession}/undo"): ("memory-reconciliation-supersession-undo", MEMORY_SOURCE),
    ("POST", "/api/memory/reconciliation/pins/{pin}/clear"): ("memory-reconciliation-pin-clear", MEMORY_SOURCE),
    ("GET", "/api/memory/reconciliation/counter-evidence"): ("memory-reconciliation-counter-evidence-list", MEMORY_SOURCE),
    ("POST", "/api/memory/reconciliation/counter-evidence/{counter_evidence}/acknowledge"): ("memory-reconciliation-counter-evidence-acknowledge", MEMORY_SOURCE),
}
ADDITIONS = {
    **MEMORY_TYPED,
    ("GET", "/api/tenants/{tenant}/cache-diagnostics"): ("tenant-cache-diagnostics", "server/src/apps/identity/views/tenant_administration.rs"),
    ("POST", "/federation/v0.1/scoped/execution/topology-migrations/prepare"): ("peer-topology-migration-prepare", "execution"),
    ("POST", "/federation/v0.1/scoped/execution/topology-migrations/apply"): ("peer-topology-migration-apply", "execution"),
    ("POST", "/federation/v0.1/scoped/execution/topology-migrations/outcome"): ("peer-topology-migration-outcome", "execution"),
    ("POST", "/api/threads/{id}/topology/send-holds/{hold}/lift"): ("thread-send-hold-lift", "workspaces/management"),
    ("POST", "/api/marketplace/packages/{key}/recall"): ("marketplace-playbook-recall", "marketplace/management"),
    ("PUT", "/api/threads/{id}/queues/{queue}/limit"): ("thread-queue-limit", "workspaces/management"),
    ("POST", "/api/threads/{id}/queues/{queue}/resume"): ("thread-queue-resume", "workspaces/management"),
    ("POST", "/api/threads/{id}/queues/{queue}/pilot"): ("thread-queue-pilot", "workspaces/management"),
    ("POST", "/api/threads/{id}/queues/{queue}/close"): ("thread-queue-close", "workspaces/management"),
    ("POST", "/api/threads/{id}/corrections"): ("thread-correct", "workspaces/management"),
    ("POST", "/api/tasks/{id}/unrecorded-calls/{call}/acknowledge"): ("task-call-acknowledge", "workspaces/management"),
    ("GET", "/api/threads/{id}/topology/history"): ("thread-topology-history", "workspaces/management"),
    ("POST", "/api/threads/{id}/topology/requests"): ("thread-topology-request", "workspaces/management"),
    ("POST", "/api/threads/{id}/topology/drafts"): ("thread-topology-save", "workspaces/management"),
    ("POST", "/api/threads/{id}/drafts"): ("thread-playbook-draft", "workspaces/management"),
    ("POST", "/api/registry/playbooks/import"): ("registry-playbook-import", "registry/management"),
    ("GET", "/api/threads/{id}/topology"): ("thread-topology", "workspaces/management"),
    ("POST", "/api/tenants/{tenant}/configurator/threads"): ("tenant-configurator-thread", "execution_settings"),
    ("GET", "/api/tenants/{tenant}/conductor-model"): ("tenant-conductor-model", "execution_settings"),
    ("PUT", "/api/tenants/{tenant}/conductor-model"): ("tenant-conductor-model-update", "execution_settings"),
    ("GET", "/api/nodes/{node}/kanban"): ("node-kanban", "workspaces/management"),
    ("GET", "/api/nodes/{node}/reports"): ("node-reports", "workspaces/management"),
    ("PUT", "/api/nodes/{node}/thread-visibility"): ("node-thread-visibility-update", "workspaces/management"),
    ("GET", "/api/scratch-spaces/{id}/threads"): ("scratch-threads", "server/src/apps/workspaces/views/scratch.rs"),
    ("GET", "/api/memory/grants"): ("memory-grants-list", "server/src/apps/knowledge/views/memory.rs"),
    ("GET", "/api/memory/reconciliation/counter-evidence"): ("memory-reconciliation-counter-evidence-list", "server/src/apps/knowledge/views/memory.rs"),
    ("GET", "/api/memory/reconciliation/supersessions"): ("memory-reconciliation-supersessions-list", "server/src/apps/knowledge/views/memory.rs"),
    ("POST", "/api/memory/grants/{grant}/unshare"): ("memory-grant-unshare", "server/src/apps/knowledge/views/memory.rs"),
    ("POST", "/api/memory/reconciliation/counter-evidence/{counter_evidence}/acknowledge"): ("memory-reconciliation-counter-evidence-acknowledge", "server/src/apps/knowledge/views/memory.rs"),
    ("POST", "/api/memory/reconciliation/pins/{pin}/clear"): ("memory-reconciliation-pin-clear", "server/src/apps/knowledge/views/memory.rs"),
    ("POST", "/api/memory/reconciliation/supersessions/{supersession}/undo"): ("memory-reconciliation-supersession-undo", "server/src/apps/knowledge/views/memory.rs"),
    ("POST", "/api/threads/{thread}/memory/promotions"): ("memory-promotion-create", "server/src/apps/knowledge/views/memory.rs"),
    ("POST", "/api/threads/{thread}/memory/promotions/preview"): ("memory-promotion-preview", "server/src/apps/knowledge/views/memory.rs"),
    ("GET", "/api/threads/{thread}/memory/learning"): ("memory-learning-read", "server/src/apps/knowledge/views/memory.rs"),
    ("PUT", "/api/threads/{thread}/memory/learning"): ("memory-learning-update", "server/src/apps/knowledge/views/memory.rs"),
    ("GET", "/api/executions/{id}/external-agent-history"): ("external-agent-history", "execution/external_agent_history"),
    ("GET", "/api/executions/{id}/external-agent-history/{exchange}"): ("external-agent-history-get", "execution/external_agent_history"),
    ("PUT", "/api/executions/{id}/external-agent-history/{exchange}"): ("external-agent-history-put", "execution/external_agent_history"),
    ("GET", "/api/human-requests/{id}/external-agent-sign-in"): ("external-agent-sign-in-challenge", "execution/external_agent_sign_in"),
    ("POST", "/api/human-requests/{id}/external-agent-sign-in/callback"): ("external-agent-sign-in-callback", "execution/external_agent_sign_in"),
    ("GET", "/api/scratch-spaces/{id}/layers"): ("scratch-layers", "server/src/apps/workspaces/views/scratch.rs"),
    ("GET", "/api/scratch-spaces/{id}/layers/{task}/system-changes"): ("scratch-layer-system-changes", "server/src/apps/workspaces/views/scratch.rs"),
    ("DELETE", "/api/scratch-spaces/{id}/layers/{task}"): ("scratch-layer-clear", "server/src/apps/workspaces/views/scratch.rs"),
    ("DELETE", "/api/scratch-spaces/{id}/task-layers/{layer}"): ("scratch-task-layer-discard", "server/src/apps/workspaces/views/scratch.rs"),
    ("POST", "/api/scratch-spaces/{id}/task-layers/{layer}/save-again"): ("scratch-task-layer-save-again", "server/src/apps/workspaces/views/scratch.rs"),
    ("GET", "/api/scratch-spaces/{id}/system-changes"): ("scratch-system-changes", "workspaces/scratch"),
    ("GET", "/api/tenants/{tenant}/embedding-settings"): ("tenant-embedding-settings", "embedding_settings"),
    ("PUT", "/api/tenants/{tenant}/embedding-settings"): ("tenant-embedding-settings-update", "embedding_settings"),
    ("GET", DRIVE_PATH): ("drive-browse", DRIVE_SOURCE),
    ("POST", DRIVE_PATH): ("drive-update", DRIVE_SOURCE),
    ("GET", DRIVE_PATH + "/file"): ("drive-download", DRIVE_SOURCE),
    ("POST", DRIVE_PATH + "/uploads"): ("drive-upload-start", DRIVE_SOURCE),
    ("POST", DRIVE_PATH + "/uploads/{id}/chunks"): ("drive-upload-part", DRIVE_SOURCE),
    ("POST", DRIVE_PATH + "/uploads/{id}/commit"): ("drive-upload-commit", DRIVE_SOURCE),
    ("GET", "/api/tenants/{tenant}/data-protection/impact"): ("tenant-data-protection-impact-preview", "identity/data_protection"),
    ("POST", "/api/setting-requests/{id}/answer"): ("setting-request-answer", "execution/management"),
    ("POST", "/api/tasks/{id}/remote-grants/models"): ("remote-task-models", "remote_grants"),
    ("POST", "/federation/v0.1/scoped/task-models"): ("peer-task-models", "peer_mappings"),
    ("GET", "/api/registry/{id}/{version}/reference-revocations"): ("registry-source-revocations", "registry/management"),
    ("GET", "/api/tenants/{tenant}/invitation-approvals"): ("tenant-invitation-approvals", "tenant_administration"),
    ("POST", NODE_PATH + "/default"): ("tenant-node-default", "nodes"),
    ("POST", NODE_PATH + "/deletion"): ("tenant-node-deletion", "nodes"),
    ("POST", NODE_PATH + "/restore"): ("tenant-node-restore", "nodes"),
    ("POST", NODE_PATH + "/purge"): ("tenant-node-purge", "nodes"),
    ("GET", "/api/threads"): ("thread-list", "workspaces/management"),
    # Marketplace Duty templates (#1011 D4).
    ("GET", "/api/duties/{id}/template"): ("duty-template-draft", "marketplace/duty_templates"),
    ("POST", "/api/duties/{id}/template"): ("duty-template-publish", "marketplace/duty_templates"),
    ("POST", "/api/marketplace/packages/{key}/duty"): ("marketplace-install-duty", "marketplace/duty_templates"),
    ("POST", "/api/duties/{id}/template-update"): ("duty-template-update", "marketplace/duty_templates"),
    ("GET", "/api/execution-scopes"): ("execution_scope_list", EXECUTION_SCOPE_SOURCE),
    # Deployment Administrators' capacity limits (#1168).
    ("GET", "/api/deployment/allocations"): ("deployment-allocations", CAPACITY_SOURCE),
    ("POST", "/api/scratch-spaces/{id}/system-reset"): ("scratch-system-reset", "workspaces/scratch"),
    ("GET", "/api/scratch-spaces/{id}/allocation"): ("scratch-allocation", "workspaces/scratch"),
    ("GET", "/api/deployment/outages"): ("deployment-outages", CAPACITY_SOURCE),
    ("GET", "/api/capacity-limits"): ("capacity-limits", CAPACITY_SOURCE),
    ("PUT", "/api/capacity-limits/deployment"): ("capacity-limits-deployment", CAPACITY_SOURCE),
    ("PUT", "/api/capacity-limits/tenants/{tenant}"): ("capacity-limits-tenant", CAPACITY_SOURCE),
    ("DELETE", "/api/capacity-limits/tenants/{tenant}"): ("capacity-limits-tenant-remove", CAPACITY_SOURCE),
    # Where a personal Agent's uploaded Reference Documents stand (#1168).
    ("GET", "/api/agents/personal/{id}/{version}/documents"): ("personal-agent-documents", "registry/personal_agents"),
    ("GET", "/api/execution-scopes/{id}/session"): ("core_session_status", EXECUTION_SCOPE_SOURCE),
    ("POST", "/api/execution-scopes/{id}/steer"): ("core_session_steer", EXECUTION_SCOPE_SOURCE),
    ("GET", "/api/executions/{id}/execution-scope"): ("execution_scope", EXECUTION_SCOPE_SOURCE),
    ("GET", "/api/executions/{id}/core-operations/{operation}/files/{file}/download"): ("command_output_download", EXECUTION_SCOPE_SOURCE),
    ("POST", "/api/threads/{id}/scratch/clear"): ("thread-scratch-clear", "workspaces/scratch"),
    ("GET", "/api/threads/{id}/executions"): ("thread-executions", "execution/management"),
    # A named successor takes a Duty over (#991, ADR 0145).
    ("POST", "/api/duties/{id}/take-over"): ("duty-take-over", "workspaces/duties"),
    ("GET", REGISTRATION_KEYS): ("tenant-registration-keys", "manual_keys"),
    ("POST", REGISTRATION_KEYS): ("tenant-registration-keys-change", "manual_keys"),
    ("GET", "/api/authorization/{tenant}/catalog/requests/pending/count"): ("authorization-catalog-requests-pending-count", "policies"),
    ("GET", "/api/tenants/{tenant}/approval-request-mail/mine"): ("catalog-mail-preference", "policies"),
    ("POST", "/api/tenants/{tenant}/approval-request-mail/mine"): ("catalog-set-mail-preference", "policies"),
    # A person's and a Tenant's time zone (#1867).
    ("GET", "/api/tenants/{tenant}/time-zone/mine"): ("time-zone-mine", "time_zones"),
    ("POST", "/api/tenants/{tenant}/time-zone/mine"): ("time-zone-set-mine", "time_zones"),
    ("PUT", "/api/tenants/{tenant}/time-zone"): ("tenants-time-zone", "time_zones"),
    ("GET", "/api/tenants/{tenant}/instructions"): ("tenant-instructions", "standing_instructions"),
    ("PUT", "/api/tenants/{tenant}/instructions"): ("tenant-instructions-update", "standing_instructions"),
    ("GET", NODE_PATH + "/instructions"): ("node-instructions", "standing_instructions"),
    ("PUT", NODE_PATH + "/instructions"): ("node-instructions-update", "standing_instructions"),
    # Saved Site Sign-ins (ADR 0164).
    ("GET", "/api/tenants/{tenant}/site-signins/mine"): ("site-signin-mine", "site_signins"),
    ("DELETE", "/api/tenants/{tenant}/site-signins/mine/{domain}"): ("site-signin-delete-mine", "site_signins"),
    ("DELETE", "/api/tenants/{tenant}/site-signins"): ("site-signin-administer", "site_signins"),
    ("GET", "/api/tenants/{tenant}/budgets"): ("budgets", "budgets"),
    ("POST", "/api/tenants/{tenant}/budgets"): ("budgets-create", "budgets"),
    ("PUT", "/api/tenants/{tenant}/budgets/{budget}"): ("budgets-update", "budgets"),
    ("DELETE", "/api/tenants/{tenant}/budgets/{budget}"): ("budgets-delete", "budgets"),
    ("GET", "/api/tenants/{tenant}/org-chart"): ("org-chart", "org_chart"),
    ("POST", "/api/tenants/{tenant}/flows/{root_task}/stop"): ("flow-stop", "org_chart"),
    ("POST", "/federation/v0.1/scoped/duty-events"): ("duty-node-event", "duty_events"),
    ("POST", "/api/duties/{id}/events/{event}/redeliver"): ("duty-event-redeliver", "server/src/apps/workspaces/views/duty_events.rs"),
    ("POST", "/api/app"): ("app-graphql", "server/src/apps/collections/graphql.rs"),
    ("GET", "/api/app/drive/content"): ("app-drive-content", "server/src/apps/collections/drive_content.rs"),
    ("GET", "/api/registry/{id}/{version}/script/effects"): ("script-tool-effects", "registry/script_tools"),
    ("GET", "/api/registry/{id}/{version}/script/tests"): ("script-tool-tests", "registry/script_tools"),
    ("GET", "/api/registry/{id}/{version}/script/invocations"): ("script-tool-invocations", "registry/script_tools"),
    ("GET", "/api/registry/{id}/{version}/script/data-flows"): ("script-tool-data-flows", "registry/script_tools"),
    ("PUT", "/api/registry/{id}/{version}/script/data-flows"): ("script-tool-data-flows-set", "registry/script_tools"),
    ("POST", "/api/registry/{id}/{version}/script/try"): ("script-tool-try", "registry/script_tools"),
    # Tenant Apps and App Placements (#1658).
    ("GET", "/api/tenant-apps"): ("tenant-app-list", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/tenant-apps/install"): ("tenant-app-install", "server/src/apps/tenant_apps/views.rs"),
    ("GET", "/api/tenant-apps/{app_id}"): ("tenant-app-get", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/tenant-apps/{app_id}/serving-version"): ("tenant-app-serving-version", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/tenant-apps/{app_id}/versions/{version}/publish"): ("tenant-app-version-publish", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/marketplace/packages/{key}/app"): ("marketplace-take-in-app", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/tenant-apps/{app_id}/versions/{version}/trial"): ("tenant-app-version-trial", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/tenant-apps/{app_id}/versions/{version}/withdraw"): ("tenant-app-version-withdraw", "server/src/apps/tenant_apps/views.rs"),
    ("PATCH", "/api/tenant-apps/{app_id}/always-on"): ("tenant-app-always-on", "server/src/apps/tenant_apps/views.rs"),
    ("GET", "/api/app-placements"): ("app-placement-list", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/app-placements"): ("app-placement-create", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/app-placements/warm"): ("app-placement-warm", "server/src/apps/tenant_apps/views.rs"),
    ("GET", "/api/app-placements/{id}"): ("app-placement-get", "server/src/apps/tenant_apps/views.rs"),
    ("PATCH", "/api/app-placements/{id}"): ("app-placement-update", "server/src/apps/tenant_apps/views.rs"),
    ("DELETE", "/api/app-placements/{id}"): ("app-placement-delete", "server/src/apps/tenant_apps/views.rs"),
    ("GET", "/api/app-placements/{id}/audit"): ("app-placement-audit", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/app-placements/{id}/ticket"): ("app-placement-ticket", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/app-placements/{id}/pin"): ("app-placement-pin", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/app-placements/{id}/duty-drafts"): ("app-placement-duty-draft", "server/src/apps/tenant_apps/views.rs"),
    ("POST", "/api/app-placements/{id}/duties"): ("app-placement-duty-create", "server/src/apps/tenant_apps/views.rs"),
    ("DELETE", "/api/app-placements/{id}/pin"): ("app-placement-unpin", "server/src/apps/tenant_apps/views.rs"),
}
# An existing method/path whose stale catalog spelling predates both normal
# native exports. This migration is exact; arbitrary name drift still fails.
LEGACY_RENAMES = {
    ("POST", "/api/tasks/{task}/remote-grants/{grant}/human-requests/answer"):
        ("remote-human-answer", "remote_human_answer"),
}


def object_without_duplicates(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def read_json(path):
    return json.loads(path.read_text(), object_pairs_hook=object_without_duplicates)


def native_routes(text):
    routes = {}
    for raw in text.splitlines():
        line = re.sub(r"^\[INFO\]\s*", "", raw).strip()
        if not line.startswith("/"):
            continue
        match = ROUTE.fullmatch(line)
        if match is None:
            raise ValueError(f"unparsed native route: {line}")
        path, methods, name, _namespace = match.groups()
        for method in re.findall(METHOD_PATTERN, methods):
            identity = (method, path)
            if identity in routes:
                raise ValueError(f"duplicate native route: {method} {path}")
            routes[identity] = None if name == "-" else name
    if not routes:
        raise ValueError("native route inventory is empty")
    return routes


def reference(document, ref):
    if not isinstance(ref, str) or not ref.startswith("#/"):
        raise ValueError(f"only local native references are supported: {ref}")
    value = document
    for token in ref[2:].split("/"):
        token = token.replace("~1", "/").replace("~0", "~")
        if not isinstance(value, dict) or token not in value:
            raise ValueError(f"unresolved native reference: {ref}")
        value = value[token]
    return value


def resolve_object(document, value):
    seen = set()
    while isinstance(value, dict) and "$ref" in value:
        ref = value["$ref"]
        if len(value) != 1 or ref in seen:
            raise ValueError(f"ambiguous native object reference: {ref}")
        seen.add(ref)
        value = reference(document, ref)
    if not isinstance(value, dict):
        raise ValueError("native operation metadata must be an object")
    return value


def schema_contract(document, schema):
    definitions = {}

    def visit(value):
        if isinstance(value, list):
            for item in value:
                visit(item)
        elif isinstance(value, dict):
            if "$ref" in value:
                ref = value["$ref"]
                prefix = "#/components/schemas/"
                if not isinstance(ref, str) or not ref.startswith(prefix):
                    raise ValueError(f"unsupported native schema reference: {ref}")
                encoded = ref[len(prefix):]
                if "/" in encoded:
                    raise ValueError(f"unsupported native schema sub-reference: {ref}")
                name = encoded.replace("~1", "/").replace("~0", "~")
                target = reference(document, ref)
                if name not in definitions:
                    definitions[name] = deepcopy(target)
                    visit(target)
            for key, child in value.items():
                if key != "$ref":
                    visit(child)

    visit(schema)
    return {"schema": deepcopy(schema), "definitions": definitions}


def operations(document):
    result = {}
    for path, raw_item in document["paths"].items():
        if not path.startswith("/"):
            raise ValueError(f"invalid native OpenAPI path: {path}")
        item = resolve_object(document, raw_item)
        for method, operation in item.items():
            if method.upper() in METHODS:
                identity = (method.upper(), path)
                if method != method.lower() or identity in result:
                    raise ValueError(f"ambiguous native operation: {identity}")
                result[identity] = (item, resolve_object(document, operation))
            elif method.lower() == "trace":
                raise ValueError(f"unsupported native HTTP method: {method} {path}")
    return result


def parameters(document, item, operation):
    merged = {}
    # OpenAPI explicitly permits an operation to override a path parameter.
    for owner in (item, operation):
        local = {}
        for raw in owner.get("parameters", []):
            parameter = resolve_object(document, raw)
            identity = (parameter["in"], parameter["name"])
            if identity in local:
                raise ValueError(f"duplicate native parameter: {identity}")
            local[identity] = parameter
            if "schema" in parameter:
                schema_contract(document, parameter["schema"])
        merged.update(local)
    return merged.values()


def project(showurls, document, reviewed):
    registered = native_routes(showurls)
    public = operations(document)
    # Registered typed Memory API routes cannot fall back to transport-only
    # metadata after their catalog entries have been created.
    for identity in sorted(set(registered) & set(MEMORY_TYPED)):
        if identity not in public:
            raise ValueError(f"typed Memory operation missing from native OpenAPI: {identity}")
        _, operation = public[identity]
        response = resolve_object(document, operation.get("responses", {}).get("200", {}))
        schema = response.get("content", {}).get("application/json", {}).get("schema")
        if not schema:
            raise ValueError(f"typed Memory response missing from native OpenAPI: {identity}")
    extras = sorted(set(public) - set(registered))
    if extras:
        raise ValueError(f"OpenAPI operations absent from native inventory: {extras}")
    metadata = {}
    for route in reviewed:
        identity = (route["method"], route["path"])
        if identity in metadata:
            raise ValueError(f"duplicate reviewed route: {identity}")
        metadata[identity] = route
    result = []
    # Reviewed order controls layout only. Native reflection still owns which
    # identities exist; new operations are appended in deterministic order.
    ordered = [identity for identity in metadata if identity in registered]
    ordered.extend(sorted(set(registered) - set(metadata)))
    for method, path in ordered:
        identity = (method, path)
        native_name = registered[identity]
        prior = metadata.get(identity)
        if prior is None:
            addition = ADDITIONS.get(identity)
            if addition is None or native_name != addition[0]:
                raise ValueError(f"unannotated native route: {method} {path}")
            name, module = addition
            if module.startswith("server/"):
                source = module
            elif "/" in module:
                app, view = module.rsplit("/", 1)
                source = f"server/src/apps/{app}/views/{view}.rs"
            else:
                source = f"server/src/apps/identity/views/{module}.rs"
            prior = {"name": name, "source": source}
            if identity not in public:
                raise ValueError(f"new typed operation missing from native OpenAPI: {identity}")
        name = prior["name"]
        rename = LEGACY_RENAMES.get(identity)
        if rename is not None and (name, native_name) == rename:
            name = rename[1]
        # HEAD companions have reviewed distinct Bruno names, while showurls
        # reports the original route name for both methods of the same handler.
        native_names = {name}
        if method == "HEAD" and name.endswith("-head"):
            native_names.add(name.removesuffix("-head"))
        if native_name is not None and native_name not in native_names:
            raise ValueError(f"native/reviewed operation name differs: {method} {path}")
        route = {"method": method, "path": path, "name": name, "source": prior["source"]}
        if "offerings" in prior:
            route["offerings"] = deepcopy(prior["offerings"])
        if identity not in public:
            # Unsupported-public-operation transport metadata is reviewed, not
            # schema authority. Never retain an old payload schema here.
            for field in ("json", "uuid_parameters", "query_parameters"):
                route[field] = deepcopy(prior[field])
        else:
            item, operation = public[identity]
            if operation.get("operationId") != name:
                raise ValueError(f"native OpenAPI operationId differs: {method} {path}")
            body = resolve_object(document, operation.get("requestBody", {}))
            content = body.get("content", {})
            route["json"] = "application/json" in content
            for media in content.values():
                if "schema" in media:
                    schema_contract(document, media["schema"])
            params = list(parameters(document, item, operation))
            route["uuid_parameters"] = sorted(
                parameter["name"] for parameter in params
                if parameter["in"] == "path"
                and resolve_object(document, parameter.get("schema", {})).get("format") == "uuid"
            )
            route["query_parameters"] = sorted(
                parameter["name"] for parameter in params if parameter["in"] == "query"
            )
            responses = {}
            for status, raw_response in sorted(operation.get("responses", {}).items()):
                response = resolve_object(document, raw_response)
                for media, value in response.get("content", {}).items():
                    if "schema" in value:
                        contract = schema_contract(document, value["schema"])
                        if media == "application/json":
                            responses[status] = contract
            if responses:
                route["responses"] = responses
        result.append(route)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--showurls", required=True, type=Path, help="Saved unfiltered native showurls output")
    parser.add_argument("--openapi", required=True, type=Path, help="Saved native openapi JSON")
    parser.add_argument("--metadata", required=True, type=Path, help="Current reviewed Bruno catalog")
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--output", type=Path, help="Write the projected catalog")
    mode.add_argument("--check", type=Path, help="Compare with this committed catalog without writing")
    args = parser.parse_args()
    try:
        catalog = project(args.showurls.read_text(), read_json(args.openapi), read_json(args.metadata))
        encoded = json.dumps(catalog, indent=2, sort_keys=True) + "\n"
        if args.check:
            # Repository JSON formatting may compact arrays. Compare native
            # structure while retaining value types and semantic array order.
            if json.dumps(read_json(args.check), sort_keys=True) != json.dumps(catalog, sort_keys=True):
                raise ValueError("Bruno catalog differs from the saved native projection")
        else:
            args.output.write_text(encoded)
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.exit(1, f"Bruno catalog export failed: {error}\n")
    print(f"Bruno native catalog: {len(catalog)} endpoints")


if __name__ == "__main__":
    main()
