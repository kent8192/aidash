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

from bruno_catalog import pack, read_json, reference, schema_contract, unpack

METHODS = {"GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"}
METHOD_PATTERN = "(?:GET|HEAD|POST|PUT|PATCH|DELETE|OPTIONS)"
ROUTE = re.compile(
    rf"^(/\S*)\s+({METHOD_PATTERN}(?:,\s*{METHOD_PATTERN})*)\s+(\S+)\s+(\S+)\s*$"
)
EXECUTION_SCOPE_SOURCE = "server/src/apps/execution/capabilities/views/management.rs"
CAPACITY_SOURCE = "server/src/apps/execution/capabilities/views/capacity.rs"
MEMORY_PATH = "/api/workspaces/{ws}/memory"
MEMORY_TYPED = {
    ("GET", MEMORY_PATH + "/search"),
    ("GET", MEMORY_PATH + "/notes"),
    ("POST", MEMORY_PATH + "/notes"),
    ("PATCH", MEMORY_PATH + "/notes/{id}"),
    ("DELETE", MEMORY_PATH + "/notes/{id}"),
}
# Reviewed dispatch metadata for source-defined additions.
ADDITIONS = {
    ("GET", "/api/executions/{id}/external-agent-history"): ("external-agent-history", "execution/external_agent_history"),
    ("GET", "/api/executions/{id}/external-agent-history/{exchange}"): ("external-agent-history-get", "execution/external_agent_history"),
    ("PUT", "/api/executions/{id}/external-agent-history/{exchange}"): ("external-agent-history-put", "execution/external_agent_history"),
    ("GET", "/api/human-requests/{id}/external-agent-sign-in"): ("external-agent-sign-in-challenge", "execution/external_agent_sign_in"),
    ("POST", "/api/human-requests/{id}/external-agent-sign-in/callback"): ("external-agent-sign-in-callback", "execution/external_agent_sign_in"),
    ("POST", "/api/setting-requests/{id}/answer"): ("setting-request-answer", "execution/management"),
    ("GET", "/api/registry/{id}/{version}/reference-revocations"): ("registry-source-revocations", "registry/management"),
    # Marketplace Duty templates (#1011 D4).
    ("GET", "/api/duties/{id}/template"): ("duty-template-draft", "marketplace/duty_templates"),
    ("POST", "/api/duties/{id}/template"): ("duty-template-publish", "marketplace/duty_templates"),
    ("POST", "/api/marketplace/packages/{key}/duty"): ("marketplace-install-duty", "marketplace/duty_templates"),
    ("POST", "/api/duties/{id}/template-update"): ("duty-template-update", "marketplace/duty_templates"),
    ("GET", "/api/execution-scopes"): ("execution_scope_list", EXECUTION_SCOPE_SOURCE),
    # Deployment Administrators' capacity limits (#1168).
    ("GET", "/api/deployment/allocations"): ("deployment-allocations", CAPACITY_SOURCE),
    ("GET", "/api/deployment/outages"): ("deployment-outages", CAPACITY_SOURCE),
    ("GET", "/api/capacity-limits"): ("capacity-limits", CAPACITY_SOURCE),
    ("PUT", "/api/capacity-limits/deployment"): ("capacity-limits-deployment", CAPACITY_SOURCE),
    # Where a personal Agent's uploaded Reference Documents stand (#1168).
    ("GET", "/api/agents/personal/{id}/{version}/documents"): ("personal-agent-documents", "registry/personal_agents"),
    ("GET", "/api/execution-scopes/{id}/session"): ("core_session_status", EXECUTION_SCOPE_SOURCE),
    ("POST", "/api/execution-scopes/{id}/steer"): ("core_session_steer", EXECUTION_SCOPE_SOURCE),
    ("GET", "/api/executions/{id}/execution-scope"): ("execution_scope", EXECUTION_SCOPE_SOURCE),
    ("GET", "/api/executions/{id}/core-operations/{operation}/files/{file}/download"): ("command_output_download", EXECUTION_SCOPE_SOURCE),
    ("POST", "/api/duties/{id}/events/{event}/redeliver"): ("duty-event-redeliver", "server/src/apps/workspaces/views/duty_events.rs"),
    ("GET", "/api/registry/{id}/{version}/script/effects"): ("script-tool-effects", "registry/script_tools"),
    ("GET", "/api/registry/{id}/{version}/script/tests"): ("script-tool-tests", "registry/script_tools"),
    ("GET", "/api/registry/{id}/{version}/script/invocations"): ("script-tool-invocations", "registry/script_tools"),
    ("GET", "/api/registry/{id}/{version}/script/data-flows"): ("script-tool-data-flows", "registry/script_tools"),
    ("PUT", "/api/registry/{id}/{version}/script/data-flows"): ("script-tool-data-flow-decide", "registry/script_tools"),
    ("POST", "/api/registry/{id}/{version}/script/try"): ("script-tool-try", "registry/script_tools"),
}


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
    for identity in sorted(registered.keys() & MEMORY_TYPED):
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
            if identity in MEMORY_TYPED and native_name:
                # Native reflection and operationId must agree on the handler.
                addition = (native_name, "knowledge/memory")
            else:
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
        metadata = read_json(args.metadata)
        # Legacy arrays are valid only as input to the one-way migration.
        reviewed = metadata if isinstance(metadata, list) else unpack(metadata)
        routes = project(args.showurls.read_text(), read_json(args.openapi), reviewed)
        catalog = pack(routes)
        encoded = json.dumps(catalog, sort_keys=True) + "\n"
        if args.check:
            # Repository JSON formatting may compact arrays. Compare native
            # structure while retaining value types and semantic array order.
            if json.dumps(read_json(args.check), sort_keys=True) != json.dumps(catalog, sort_keys=True):
                raise ValueError("Bruno catalog differs from the saved native projection")
        else:
            args.output.write_text(encoded)
    except (OSError, ValueError, KeyError, TypeError) as error:
        parser.exit(1, f"Bruno catalog export failed: {error}\n")
    print(f"Bruno native catalog: {len(routes)} endpoints")


if __name__ == "__main__":
    main()
