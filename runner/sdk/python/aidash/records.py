"""Versioned Collection Record operations matching #1655 App API GraphQL."""

from __future__ import annotations

from typing import Any, Sequence

from .client import AidashError, AppClient, get_client

_RECORD_FIELDS = """
id
collectionId
version
data
createdBy
createdAt
updatedBy
updatedAt
deletedAt
deletedBy
purgeAfter
"""

_QUERY_RECORDS = f"""
query Records(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $filter: JSON,
  $sort: [SortSpecInput!],
  $limit: Int,
  $offset: Int,
  $includeDeleted: Boolean,
  $includeReferences: [String!]
) {{
  records(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    filter: $filter,
    sort: $sort,
    limit: $limit,
    offset: $offset,
    includeDeleted: $includeDeleted,
    includeReferences: $includeReferences
  ) {{
    records {{ {_RECORD_FIELDS} }}
    total
    limit
    offset
    references
  }}
}}
"""

_QUERY_RECORD = f"""
query Record(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $id: ID!,
  $includeDeleted: Boolean
) {{
  record(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    id: $id,
    includeDeleted: $includeDeleted
  ) {{
    {_RECORD_FIELDS}
  }}
}}
"""

_QUERY_RECORD_VERSIONS = """
query RecordVersions(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $recordId: ID!,
  $limit: Int,
  $offset: Int
) {
  recordVersions(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    recordId: $recordId,
    limit: $limit,
    offset: $offset
  ) {
    id
    recordId
    collectionId
    version
    changeKind
    data
    changedFields
    provenance {
      changedBy
      changedAt
      runId
      appVersionId
      scriptToolVersion
      causeEventId
    }
    evidence
  }
}
"""

_QUERY_AGGREGATE_RECORDS = """
query AggregateRecords(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $filter: JSON,
  $groupBy: [GroupBySpecInput!],
  $aggregates: [AggregateSpecInput!]!
) {
  aggregateRecords(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    filter: $filter,
    groupBy: $groupBy,
    aggregates: $aggregates
  ) {
    groups
    totalCount
    values
    skipped
  }
}
"""

_WRITE_ONLY_RECORD_FIELDS = """
id
collectionId
version
"""

def _write_selection(write_only: bool) -> str:
    if write_only:
        return f"record {{ {_WRITE_ONLY_RECORD_FIELDS} }}\n    version"
    return f"record {{ {_RECORD_FIELDS} }}\n    version\n    changedFields"


def _batch_selection(write_only: bool) -> str:
    fields = _WRITE_ONLY_RECORD_FIELDS if write_only else _RECORD_FIELDS
    return f"changeKind\n    record {{ {fields} }}"


_MUTATION_INSERT_RECORD = f"""
mutation InsertRecord(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $data: JSON!,
  $evidence: JSON,
  $idempotencyKey: String
) {{
  insertRecord(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    data: $data,
    evidence: $evidence,
    idempotencyKey: $idempotencyKey
  ) {{
    record {{ {_RECORD_FIELDS} }}
    version
    changedFields
  }}
}}
"""

_MUTATION_UPDATE_RECORD = f"""
mutation UpdateRecord(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $id: ID!,
  $expectedVersion: Int!,
  $patch: JSON!,
  $evidence: JSON,
  $idempotencyKey: String
) {{
  updateRecord(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    id: $id,
    expectedVersion: $expectedVersion,
    patch: $patch,
    evidence: $evidence,
    idempotencyKey: $idempotencyKey
  ) {{
    record {{ {_RECORD_FIELDS} }}
    version
    changedFields
  }}
}}
"""

_MUTATION_DELETE_RECORD = f"""
mutation DeleteRecord(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $id: ID!,
  $expectedVersion: Int!,
  $evidence: JSON,
  $idempotencyKey: String
) {{
  deleteRecord(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    id: $id,
    expectedVersion: $expectedVersion,
    evidence: $evidence,
    idempotencyKey: $idempotencyKey
  ) {{
    record {{ {_RECORD_FIELDS} }}
    version
    changedFields
  }}
}}
"""

_MUTATION_RESTORE_RECORD = f"""
mutation RestoreRecord(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $id: ID!,
  $evidence: JSON,
  $idempotencyKey: String
) {{
  restoreRecord(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    id: $id,
    evidence: $evidence,
    idempotencyKey: $idempotencyKey
  ) {{
    record {{ {_RECORD_FIELDS} }}
    version
    changedFields
  }}
}}
"""

_MUTATION_BATCH_WRITE_RECORDS = f"""
mutation BatchWriteRecords(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $operations: JSON!,
  $idempotencyKey: String
) {{
  batchWriteRecords(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    operations: $operations,
    idempotencyKey: $idempotencyKey
  ) {{
    changeKind
    record {{ {_RECORD_FIELDS} }}
  }}
}}
"""


def _collection_vars(
    collection: str | None,
    collection_id: str | None,
) -> dict[str, Any]:
    if collection is not None and collection_id is not None:
        raise AidashError(
            "specify either collection or collection_id, not both",
            code="INVALID",
        )
    if collection is not None:
        return {"collectionName": collection}
    if collection_id is not None:
        return {"collectionId": collection_id}
    raise AidashError(
        "either collection (name) or collection_id is required",
        code="INVALID",
    )


def query(
    collection: str | None = None,
    *,
    node: str | None = None,
    collection_id: str | None = None,
    filter: dict[str, Any] | None = None,
    sort: Sequence[dict[str, Any]] | None = None,
    limit: int | None = None,
    offset: int | None = None,
    include_deleted: bool = False,
    include_references: Sequence[str] | None = None,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Query Records in a Collection via GraphQL `records`."""
    c = client or get_client()
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        **_collection_vars(collection, collection_id),
        "filter": filter,
        "sort": list(sort) if sort is not None else None,
        "limit": limit,
        "offset": offset,
        "includeDeleted": include_deleted,
        "includeReferences": list(include_references) if include_references is not None else None,
    }
    return c.graphql(_QUERY_RECORDS, variables)["records"]


def get(
    collection: str | None,
    record_id: str,
    *,
    node: str | None = None,
    collection_id: str | None = None,
    include_deleted: bool = False,
    client: AppClient | None = None,
) -> dict[str, Any] | None:
    """Fetch a single Record by ID via GraphQL `record`, or `None` if absent."""
    c = client or get_client()
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        **_collection_vars(collection, collection_id),
        "id": record_id,
        "includeDeleted": include_deleted,
    }
    return c.graphql(_QUERY_RECORD, variables)["record"]


def versions(
    collection: str | None,
    record_id: str,
    *,
    node: str | None = None,
    collection_id: str | None = None,
    limit: int | None = None,
    offset: int | None = None,
    client: AppClient | None = None,
) -> list[dict[str, Any]]:
    """List immutable version history for a Record via GraphQL `recordVersions`."""
    c = client or get_client()
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        **_collection_vars(collection, collection_id),
        "recordId": record_id,
        "limit": limit,
        "offset": offset,
    }
    return c.graphql(_QUERY_RECORD_VERSIONS, variables)["recordVersions"]


def aggregate(
    collection: str | None,
    aggregates: Sequence[dict[str, Any]],
    *,
    node: str | None = None,
    collection_id: str | None = None,
    filter: dict[str, Any] | None = None,
    group_by: Sequence[dict[str, Any]] | None = None,
    client: AppClient | None = None,
) -> list[dict[str, Any]]:
    """Compute typed aggregations over Records via GraphQL `aggregateRecords`."""
    c = client or get_client()
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        **_collection_vars(collection, collection_id),
        "filter": filter,
        "groupBy": list(group_by) if group_by is not None else None,
        "aggregates": list(aggregates),
    }
    return c.graphql(_QUERY_AGGREGATE_RECORDS, variables)["aggregateRecords"]


def insert(
    collection: str | None,
    data: dict[str, Any],
    *,
    node: str | None = None,
    collection_id: str | None = None,
    evidence: list[dict[str, Any]] | None = None,
    idempotency_key: str | None = None,
    write_only: bool = False,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Insert a new Record via GraphQL `insertRecord`."""
    c = client or get_client()
    query = _MUTATION_INSERT_RECORD if not write_only else f"""
mutation InsertRecord(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $data: JSON!,
  $evidence: JSON,
  $idempotencyKey: String
) {{
  insertRecord(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    data: $data,
    evidence: $evidence,
    idempotencyKey: $idempotencyKey
  ) {{
    {_write_selection(True)}
  }}
}}
"""
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        **_collection_vars(collection, collection_id),
        "data": data,
        "evidence": evidence,
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(query, variables)["insertRecord"]


def update(
    collection: str | None,
    record_id: str,
    expected_version: int,
    patch: dict[str, Any],
    *,
    node: str | None = None,
    collection_id: str | None = None,
    evidence: list[dict[str, Any]] | None = None,
    idempotency_key: str | None = None,
    write_only: bool = False,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Update a Record with RFC 7396 Merge Patch via GraphQL `updateRecord`."""
    c = client or get_client()
    query = _MUTATION_UPDATE_RECORD if not write_only else f"""
mutation UpdateRecord(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $id: ID!,
  $expectedVersion: Int!,
  $patch: JSON!,
  $evidence: JSON,
  $idempotencyKey: String
) {{
  updateRecord(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    id: $id,
    expectedVersion: $expectedVersion,
    patch: $patch,
    evidence: $evidence,
    idempotencyKey: $idempotencyKey
  ) {{
    {_write_selection(True)}
  }}
}}
"""
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        **_collection_vars(collection, collection_id),
        "id": record_id,
        "expectedVersion": expected_version,
        "patch": patch,
        "evidence": evidence,
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(query, variables)["updateRecord"]


def delete(
    collection: str | None,
    record_id: str,
    expected_version: int,
    *,
    node: str | None = None,
    collection_id: str | None = None,
    evidence: list[dict[str, Any]] | None = None,
    idempotency_key: str | None = None,
    write_only: bool = False,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Soft-delete a Record via GraphQL `deleteRecord`."""
    c = client or get_client()
    query = _MUTATION_DELETE_RECORD if not write_only else f"""
mutation DeleteRecord(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $id: ID!,
  $expectedVersion: Int!,
  $evidence: JSON,
  $idempotencyKey: String
) {{
  deleteRecord(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    id: $id,
    expectedVersion: $expectedVersion,
    evidence: $evidence,
    idempotencyKey: $idempotencyKey
  ) {{
    {_write_selection(True)}
  }}
}}
"""
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        **_collection_vars(collection, collection_id),
        "id": record_id,
        "expectedVersion": expected_version,
        "evidence": evidence,
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(query, variables)["deleteRecord"]


def restore(
    collection: str | None,
    record_id: str,
    *,
    node: str | None = None,
    collection_id: str | None = None,
    evidence: list[dict[str, Any]] | None = None,
    idempotency_key: str | None = None,
    write_only: bool = False,
    client: AppClient | None = None,
) -> dict[str, Any]:
    """Restore a soft-deleted Record via GraphQL `restoreRecord`."""
    c = client or get_client()
    query = _MUTATION_RESTORE_RECORD if not write_only else f"""
mutation RestoreRecord(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $id: ID!,
  $evidence: JSON,
  $idempotencyKey: String
) {{
  restoreRecord(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    id: $id,
    evidence: $evidence,
    idempotencyKey: $idempotencyKey
  ) {{
    {_write_selection(True)}
  }}
}}
"""
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        **_collection_vars(collection, collection_id),
        "id": record_id,
        "evidence": evidence,
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(query, variables)["restoreRecord"]


def batch(
    collection: str | None,
    operations: Sequence[dict[str, Any]],
    *,
    node: str | None = None,
    collection_id: str | None = None,
    idempotency_key: str | None = None,
    write_only: bool = False,
    client: AppClient | None = None,
) -> list[dict[str, Any]]:
    """Execute atomic batch Record writes via GraphQL `batchWriteRecords`."""
    c = client or get_client()
    query = _MUTATION_BATCH_WRITE_RECORDS if not write_only else f"""
mutation BatchWriteRecords(
  $node: String!,
  $collectionId: ID,
  $collectionName: String,
  $operations: JSON!,
  $idempotencyKey: String
) {{
  batchWriteRecords(
    node: $node,
    collectionId: $collectionId,
    collectionName: $collectionName,
    operations: $operations,
    idempotencyKey: $idempotencyKey
  ) {{
    {_batch_selection(True)}
  }}
}}
"""
    variables: dict[str, Any] = {
        "node": c.resolve_node(node, required=True),
        **_collection_vars(collection, collection_id),
        "operations": list(operations),
        "idempotencyKey": idempotency_key,
    }
    return c.graphql(query, variables)["batchWriteRecords"]
