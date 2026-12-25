/**
 * GraphQL query and mutation strings for this app.
 *
 * Note: `.graphql` / `.gql` files are rejected by `app-check` (#1658), so keep
 * App API query documents in TypeScript modules under `api/`.
 */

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

export const VIEWER_CONTEXT_QUERY = `
  query ViewerContext {
    settings {
      viewer {
        subject
        displayName
        timeZone
        locale
      }
      nodes {
        name
        label
        isDefault
      }
    }
  }
`;

export const LIST_RECORDS_QUERY = `
  query ListRecords($node: String!, $collection: String!, $limit: Int!, $offset: Int!) {
    records(node: $node, collectionName: $collection, limit: $limit, offset: $offset) {
      records {
        id
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
      }
      total
      limit
      offset
    }
  }
`;

export const INSERT_RECORD_MUTATION = `
  mutation InsertRecord($node: String!, $collection: String!, $data: JSON!) {
    insertRecord(node: $node, collectionName: $collection, data: $data) {
      record {
        id
        version
        data
        createdBy
        createdAt
        updatedBy
        updatedAt
      }
    }
  }
`;
