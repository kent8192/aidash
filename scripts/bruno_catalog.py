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


def local_definitions(routes):
    for route in routes:
        for response in route.get("responses", {}).values():
            yield response.get("definitions", {})


def pack(routes):
    routes = deepcopy(routes)
    pool = {}
    for definitions in local_definitions(routes):
        for name, body in definitions.items():
            key = digest(body)
            if pool.setdefault(key, body) != body:
                raise ValueError(f"conflicting schema definitions for {key}")
            definitions[name] = key
    return {"routes": routes, "definitions": pool}


def unpack(catalog):
    if not isinstance(catalog, dict) or catalog.keys() != {"routes", "definitions"}:
        raise ValueError("expected a Bruno catalog with routes and definitions")
    pool = catalog["definitions"]
    if not isinstance(pool, dict) or not isinstance(catalog["routes"], list):
        raise ValueError("invalid Bruno catalog structure")
    for key, body in pool.items():
        if key != digest(body):
            raise ValueError(f"incorrect schema digest: {key}")
    routes = deepcopy(catalog["routes"])
    unused = set(pool)
    for definitions in local_definitions(routes):
        for name, key in definitions.items():
            if not isinstance(key, str) or key not in pool:
                raise ValueError(f"missing schema definition for {name}")
            definitions[name] = deepcopy(pool[key])
            unused.discard(key)
    if unused:
        raise ValueError(f"unused schema definitions: {sorted(unused)}")
    return routes
