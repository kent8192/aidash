/** GraphQL documents of the App API calls this app makes. */

export const PLACEMENT_SETTINGS_QUERY = `
  query PlacementSettings {
    placementSettings {
      placementId
      node
      name
      settings
    }
  }
`;

export const RECORDS_QUERY = `
  query CollectionRecords(
    $node: String!
    $collectionName: String
    $filter: JSON
    $sort: [SortSpecInput!]
    $limit: Int
    $offset: Int
  ) {
    records(
      node: $node
      collectionName: $collectionName
      filter: $filter
      sort: $sort
      limit: $limit
      offset: $offset
    ) {
      records {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
        deletedAt
      }
      total
      limit
      offset
    }
  }
`;

export const RECORD_QUERY = `
  query CollectionRecord($node: String!, $collectionName: String, $id: ID!) {
    record(node: $node, collectionName: $collectionName, id: $id) {
      id
      collectionId
      version
      data
      createdBy
      createdAt
      updatedBy
      updatedAt
      deletedAt
    }
  }
`;

export const INSERT_RECORD_MUTATION = `
  mutation InsertRecord($node: String!, $collectionName: String, $data: JSON!) {
    insertRecord(node: $node, collectionName: $collectionName, data: $data) {
      record {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
      }
      version
      changedFields
    }
  }
`;

export const UPDATE_RECORD_MUTATION = `
  mutation UpdateRecord(
    $node: String!
    $collectionName: String
    $id: ID!
    $expectedVersion: Int!
    $patch: JSON!
  ) {
    updateRecord(
      node: $node
      collectionName: $collectionName
      id: $id
      expectedVersion: $expectedVersion
      patch: $patch
    ) {
      record {
        id
        collectionId
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
      }
      version
      changedFields
    }
  }
`;

export const AGGREGATE_RECORDS_QUERY = `
  query AggregateRecords(
    $node: String!
    $collectionName: String
    $filter: JSON
    $groupBy: [GroupBySpecInput!]
    $aggregates: [AggregateSpecInput!]!
  ) {
    aggregateRecords(
      node: $node
      collectionName: $collectionName
      filter: $filter
      groupBy: $groupBy
      aggregates: $aggregates
    ) {
      groups
      totalCount
      values
      skipped
    }
  }
`;
