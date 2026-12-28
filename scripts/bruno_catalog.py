"""Share identical schema bodies without changing response-local reference names."""

from copy import deepcopy
import hashlib
import json


def object_without_duplicates(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise ValueError(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def read_json(path):
    return json.loads(path.read_text(), object_pairs_hook=object_without_duplicates)


def digest(body):
    encoded = json.dumps(body, sort_keys=True, separators=(",", ":")).encode()
    return hashlib.sha256(encoded).hexdigest()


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


def responses(routes):
    for route in routes:
        yield from route.get("responses", {}).values()


def shared_components(routes, pool):
    """Share names only if each response can recover its exact local graph."""
    names = {}
    for response in responses(routes):
        if "schema" not in response or "definitions" not in response:
            return None
        for name, key in response["definitions"].items():
            if names.setdefault(name, key) != key:
                return None
    if not names:
        return None

    document = {"components": {"schemas": {name: pool[key] for name, key in names.items()}}}
    for response in responses(routes):
        contract = schema_contract(document, response["schema"])
        if contract["definitions"].keys() != response["definitions"].keys():
            return None
    return names


def pack(routes):
    routes = deepcopy(routes)
    pool = {}
    for response in responses(routes):
        definitions = response.get("definitions", {})
        for name, body in definitions.items():
            key = digest(body)
            if pool.setdefault(key, body) != body:
                raise ValueError(f"conflicting schema definitions for {key}")
            definitions[name] = key
    catalog = {"routes": routes, "definitions": pool}
    names = shared_components(routes, pool)
    if names:
        catalog["components"] = names
        for response in responses(routes):
            del response["definitions"]
    return catalog


def unpack(catalog):
    required = {"routes", "definitions"}
    if not isinstance(catalog, dict) or catalog.keys() not in (required, required | {"components"}):
        raise ValueError("expected a Bruno catalog with routes and definitions")
    pool = catalog["definitions"]
    if not isinstance(pool, dict) or not isinstance(catalog["routes"], list):
        raise ValueError("invalid Bruno catalog structure")
    for key, body in pool.items():
        if key != digest(body):
            raise ValueError(f"incorrect schema digest: {key}")
    routes = deepcopy(catalog["routes"])
    unused = set(pool)

    def expand(names):
        if not isinstance(names, dict):
            raise ValueError("expected schema names mapped to digests")
        for name, key in names.items():
            if not isinstance(key, str) or key not in pool:
                raise ValueError(f"missing schema definition for {name}")
            names[name] = deepcopy(pool[key])
            unused.discard(key)

    if "components" in catalog:
        schemas = deepcopy(catalog["components"])
        expand(schemas)
        document = {"components": {"schemas": schemas}}
        unused_names = set(schemas)
        for response in responses(routes):
            if "schema" not in response or "definitions" in response:
                raise ValueError("expected only shared schema references")
            contract = schema_contract(document, response["schema"])
            response["definitions"] = contract["definitions"]
            unused_names.difference_update(contract["definitions"])
        if unused_names:
            raise ValueError(f"unused schema names: {sorted(unused_names)}")
    else:
        for response in responses(routes):
            expand(response.get("definitions", {}))
    if unused:
        raise ValueError(f"unused schema definitions: {sorted(unused)}")
    return routes
