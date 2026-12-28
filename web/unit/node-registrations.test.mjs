import { test } from "node:test";
import assert from "node:assert/strict";
import {
  changedRegistration,
  newRegistration,
} from "../src/node-registrations.ts";

const own = "aidash://home";
const draft = {
  source_node: " aidash://home/sibling ",
  endpoint: " https://other.example.com ",
  dashboard_origin: " https://dashboard.away.example.com ",
  key_id: " K ",
  atomic_transactions: false,
};

test("registering a Node of another Deployment pins its endpoint and key ID", () => {
  assert.deepEqual(
    newRegistration(
      { ...draft, source_node: "aidash://away/a", atomic_transactions: true },
      own,
    ),
    {
      source_node: "aidash://away/a",
      atomic_transactions: true,
      enabled: true,
      expected_revision: 0,
      endpoint: "https://other.example.com",
      dashboard_origin: "https://dashboard.away.example.com",
      key_id: "K",
    },
  );
});

const record = (overrides = {}) => ({
  node: "mine",
  source_node: "aidash://away/a",
  endpoint: "https://other.example.com",
  dashboard_origin: "https://dashboard.away.example.com",
  key_id: "K",
  atomic_transactions: false,
  enabled: true,
  revision: 3,
  actor: "oidc:x",
  created_at: "2026-10-21T00:00:00Z",
  updated_at: "2026-10-21T00:00:00Z",
  ...overrides,
});

test("enabling again sends back what the registration pinned", () => {
  assert.deepEqual(
    changedRegistration(record({ enabled: false }), { enabled: true }),
    {
      source_node: "aidash://away/a",
      atomic_transactions: false,
      enabled: true,
      expected_revision: 3,
      endpoint: "https://other.example.com",
      dashboard_origin: "https://dashboard.away.example.com",
      key_id: "K",
    },
  );
});
