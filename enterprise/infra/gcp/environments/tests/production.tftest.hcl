# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

mock_provider "google" {
  mock_resource "google_compute_network" {
    defaults = { id = "projects/aidash-production-fixture/global/networks/aidash" }
  }
  mock_resource "google_cloud_run_v2_service" { defaults = { uri = "https://production-broker.run.app" } }
  mock_resource "google_sql_database_instance" {
    defaults = {
      connection_name    = "aidash-production-fixture:us-central1:aidash-production"
      private_ip_address = "10.40.2.10"
    }
  }
  mock_resource "google_service_account" {
    defaults = {
      name  = "projects/aidash-production-fixture/serviceAccounts/runtime@aidash-production-fixture.iam.gserviceaccount.com"
      email = "runtime@aidash-production-fixture.iam.gserviceaccount.com"
    }
  }
  mock_data "google_service_account" {
    defaults = {
      name  = "projects/aidash-production-fixture/serviceAccounts/aidash-gke-nodes@aidash-production-fixture.iam.gserviceaccount.com"
      email = "aidash-gke-nodes@aidash-production-fixture.iam.gserviceaccount.com"
    }
  }
  mock_data "google_project" { defaults = { number = "123456789012" } }
  mock_data "google_kms_crypto_key_version" {
    defaults = { public_key = [{ pem = "fixture-public-key", algorithm = "EC_SIGN_ED25519" }] }
  }
}
mock_provider "cloudflare" {}
variables {
  project_id                 = "aidash-production-fixture"
  byok_project_id            = "aidash-production-byok-fixture"
  deployment_tier            = "production"
  staging_project_id         = "aidash-nonproduction-fixture"
  nonproduction_project_id   = "aidash-nonproduction-fixture"
  state_bucket               = "aidash-production-state"
  nonproduction_state_bucket = "aidash-nonproduction-state"
  deploy_service_account     = "deploy@aidash-production-fixture.iam.gserviceaccount.com"
  cloudflare_zone_id         = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  environments = { production = {
    kind        = "production"
    incarnation = "aaaaaaaaaaaa"
    generation  = 1
    running     = true
    published   = true
    spot        = false
    address     = "203.0.113.10"
  } }
}
run "isolated_regional_production" {
  command = plan
  assert {
    condition = (
      keys(module.environment) == ["production"] &&
      google_container_cluster.aidash.location == "us-central1" &&
      google_container_cluster.aidash.node_locations == toset(["us-central1-a", "us-central1-b"]) &&
      google_container_cluster.aidash.workload_identity_config[0].workload_pool == "aidash-production-fixture.svc.id.goog" &&
      length(google_service_account.nodes) == 0 &&
      google_container_node_pool.system.node_config[0].service_account == "aidash-gke-nodes@aidash-production-fixture.iam.gserviceaccount.com" &&
      google_container_node_pool.system.node_count == 1 &&
      google_container_node_pool.system.node_locations == toset(["us-central1-a", "us-central1-b"]) &&
      google_container_node_pool.system.node_config[0].resource_labels.lifecycle == "production" &&
      output.environments.production.hostname == "aidash.run" &&
      cloudflare_dns_record.environment["production"].name == "aidash.run"
    )
    error_message = "Production uses a separate regional stateless control plane, normal persistent nodes, and a fixed host."
  }
  assert {
    condition = (
      length(google_container_cluster.aidash.addons_config[0].stateful_ha_config) == 0 &&
      output.cluster.zones == tolist(["us-central1-a", "us-central1-b"]) &&
      google_sql_database_instance.aidash.database_version == "POSTGRES_17" &&
      google_sql_database_instance.aidash.settings[0].availability_type == "REGIONAL" &&
      google_sql_database_instance.aidash.settings[0].activation_policy == "ALWAYS" &&
      google_sql_database_instance.aidash.settings[0].backup_configuration[0].point_in_time_recovery_enabled &&
      !google_sql_database_instance.aidash.settings[0].ip_configuration[0].ipv4_enabled &&
      output.environments.production.cloudsql.database_name == "aidash_production"
    )
    error_message = "Production uses Regional HA Cloud SQL PostgreSQL 17 over Private IP and stateless multi-zone GKE nodes without Stateful HA (ADR 0276, ADR 0277)."
  }
}
run "production_broker_uses_production_identity" {
  command = plan
  variables {
    broker_image_lock_file = "tests/fixtures/broker-image.json"
    credential_brokers = { production = {
      enabled                                    = true
      byok_project_id                            = "aidash-production-byok-fixture"
      secret_prefix                              = "aidash-production-cred-"
      broker_service_account_email               = "aidash-production-broker@aidash-production-fixture.iam.gserviceaccount.com"
      signing_key_id                             = "projects/aidash-production-fixture/locations/us-central1/keyRings/aidash-production-capability/cryptoKeys/capability"
      tenant_secret_broker_service_account_email = "aidash-production-tsec@aidash-production-fixture.iam.gserviceaccount.com"
      tenant_secret_signing_key_id               = "projects/aidash-production-fixture/locations/us-central1/keyRings/aidash-production-capability/cryptoKeys/tenant-secret"
    } }
  }
  assert {
    condition = (
      keys(module.credential_broker) == ["production"] &&
      keys(module.tenant_secret_broker) == ["production"] &&
      module.credential_broker.production.service_account == "aidash-production-broker@aidash-production-fixture.iam.gserviceaccount.com" &&
      module.tenant_secret_broker.production.service_account == "aidash-production-tsec@aidash-production-fixture.iam.gserviceaccount.com" &&
      output.secret_prefix.production == "aidash-production-cred-" &&
      output.tenant_secret_brokers.production.audience == "production-tsec" &&
      output.tenant_secret_brokers.production.kid == "projects/aidash-production-fixture/locations/us-central1/keyRings/aidash-production-capability/cryptoKeys/tenant-secret/cryptoKeyVersions/1"
    )
    error_message = "Production capabilities and Secret Store prefixes must bind its dedicated bootstrap brokers and server key."
  }
}
run "production_rejects_shared_project" {
  command = plan
  variables {
    nonproduction_project_id = "aidash-production-fixture"
    staging_project_id       = "aidash-production-fixture"
  }
  expect_failures = [var.nonproduction_project_id]
}
run "production_rejects_shared_state" {
  command = plan
  variables { nonproduction_state_bucket = "aidash-production-state" }
  expect_failures = [var.nonproduction_state_bucket]
}
run "production_rejects_stop" {
  command = plan
  variables {
    environments = { production = {
      kind        = "production"
      incarnation = "aaaaaaaaaaaa"
      generation  = 1
      running     = false
      published   = false
      spot        = false
    } }
  }
  expect_failures = [var.environments]
}
run "production_scales_beyond_two_nodes_without_stateful_ha" {
  command = plan
  variables {
    environments = { production = {
      kind        = "production"
      incarnation = "aaaaaaaaaaaa"
      generation  = 1
      running     = true
      published   = false
      spot        = false
      nodes       = 3
    } }
  }
  assert {
    condition     = output.managed_configuration.production.nodes == 3
    error_message = "Stateless production is no longer capped at two nodes by ADR 0067 Stateful HA."
  }
}
run "production_rejects_spot" {
  command = plan
  variables {
    environments = { production = {
      kind        = "production"
      incarnation = "aaaaaaaaaaaa"
      generation  = 1
      running     = true
      published   = false
      spot        = true
    } }
  }
  expect_failures = [var.environments]
}
run "production_rejects_nonproduction_identity" {
  command = plan
  variables {
    environments = { test = {
      kind        = "test"
      incarnation = "aaaaaaaaaaaa"
      generation  = 1
      running     = true
      published   = false
      spot        = false
    } }
  }
  expect_failures = [var.environments]
}

run "production_rejects_unrelated_staging_project" {
  command = plan
  variables { staging_project_id = "aidash-unrelated-fixture" }
  expect_failures = [var.staging_project_id]
}

run "production_rejects_legacy_host_flag" {
  command = plan
  variables {
    environments = { production = {
      kind            = "production"
      legacy_hostname = true
      incarnation     = "aaaaaaaaaaaa"
      generation      = 1
      running         = true
      published       = false
      spot            = false
    } }
  }
  expect_failures = [var.environments]
}
