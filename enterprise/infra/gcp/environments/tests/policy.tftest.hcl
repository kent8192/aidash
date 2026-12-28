# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

mock_provider "google" {
  mock_resource "google_cloud_run_v2_service" { defaults = { uri = "https://broker.run.app" } }
  mock_resource "google_service_account" {
    defaults = {
      name  = "projects/aidash-fixture/serviceAccounts/fixture@aidash-fixture.iam.gserviceaccount.com"
      email = "fixture@aidash-fixture.iam.gserviceaccount.com"
    }
  }
  mock_data "google_project" { defaults = { number = "123456789012" } }
  mock_data "google_kms_crypto_key_version" {
    defaults = { public_key = [{ pem = "fixture-public-key", algorithm = "EC_SIGN_ED25519" }] }
  }
}
mock_provider "cloudflare" {}

variables {
  project_id             = "aidash-fixture"
  byok_project_id        = "aidash-byok-fixture"
  deploy_service_account = "deploy@aidash-fixture.iam.gserviceaccount.com"
  cloudflare_zone_id     = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  broker_image_lock_file = "tests/fixtures/broker-image.json"
}

run "identities_are_separated" {
  command = apply
  override_resource {
    target = google_service_account.nodes[0]
    values = {
      name  = "projects/aidash-fixture/serviceAccounts/aidash-gke-nodes@aidash-fixture.iam.gserviceaccount.com"
      email = "aidash-gke-nodes@aidash-fixture.iam.gserviceaccount.com"
    }
  }
  override_resource {
    target = module.environment["test"].google_service_account.workload["server"]
    values = {
      name  = "projects/aidash-fixture/serviceAccounts/server@aidash-fixture.iam.gserviceaccount.com"
      email = "server@aidash-fixture.iam.gserviceaccount.com"
    }
  }
  override_resource {
    target = module.environment["test"].google_service_account.workload["worker"]
    values = {
      name  = "projects/aidash-fixture/serviceAccounts/worker@aidash-fixture.iam.gserviceaccount.com"
      email = "worker@aidash-fixture.iam.gserviceaccount.com"
    }
  }
  variables {
    environments = {
      test = {
        kind        = "test"
        incarnation = "aaaaaaaaaaaa"
        generation  = 1
        running     = true
        published   = false
        spot        = true
        release_sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
      }
    }
    credential_brokers = {
      test = {
        enabled                                    = true
        byok_project_id                            = "aidash-byok-fixture"
        secret_prefix                              = "aidash-test-cred-"
        broker_service_account_email               = "aidash-test-broker@aidash-fixture.iam.gserviceaccount.com"
        signing_key_id                             = "projects/aidash-fixture/locations/us-central1/keyRings/aidash-test-capability/cryptoKeys/capability"
        tenant_secret_broker_service_account_email = "aidash-test-tsec@aidash-fixture.iam.gserviceaccount.com"
        tenant_secret_signing_key_id               = "projects/aidash-fixture/locations/us-central1/keyRings/aidash-test-capability/cryptoKeys/tenant-secret"
        tenant_secret_broker_service_account_email = "aidash-test-tsec@aidash-fixture.iam.gserviceaccount.com"
        tenant_secret_signing_key_id               = "projects/aidash-fixture/locations/us-central1/keyRings/aidash-test-capability/cryptoKeys/tenant-secret"
      }
    }
  }
  assert {
    condition     = module.credential_broker["test"].service_account == var.credential_brokers["test"].broker_service_account_email && module.tenant_secret_broker["test"].service_account == var.credential_brokers["test"].tenant_secret_broker_service_account_email
    error_message = "Environment composition must consume both broker SAs from bootstrap."
  }
  assert {
    condition = (
      google_kms_crypto_key_iam_member.broker_signer["test"].member == "serviceAccount:worker@aidash-fixture.iam.gserviceaccount.com" &&
      google_kms_crypto_key_iam_member.broker_signer["test"].role == "roles/cloudkms.signer" &&
      google_kms_crypto_key_iam_member.broker_signer["test"].crypto_key_id == module.credential_broker["test"].signing_key &&
      google_kms_crypto_key_iam_member.tenant_secret_signer["test"].member == "serviceAccount:server@aidash-fixture.iam.gserviceaccount.com" &&
      google_kms_crypto_key_iam_member.tenant_secret_signer["test"].role == "roles/cloudkms.signer" &&
      google_kms_crypto_key_iam_member.tenant_secret_signer["test"].crypto_key_id == module.tenant_secret_broker["test"].signing_key
    )
    error_message = "Only the matching worker signs provider tokens; only the server signs Tenant Secret tokens."
  }
  assert {
    condition = (
      !google_container_cluster.aidash.addons_config[0].stateful_ha_config[0].enabled &&
      output.cluster.zones == ["us-central1-a"] &&
      length(google_container_node_pool.system_standby) == 0 &&
      length(module.environment["test"].standby_node_pools) == 0
    )
    error_message = "Nonproduction stays in one zone: no standby pools and no Stateful HA (ADR 0067)."
  }
  assert {
    condition     = !contains(google_container_cluster.aidash.node_locations, google_container_cluster.aidash.location)
    error_message = "Zonal clusters must omit their primary zone from node_locations; the Google provider adds it implicitly."
  }
  assert {
    condition = (
      output.environments["test"].server_service_account == "server@aidash-fixture.iam.gserviceaccount.com" &&
      output.environments["test"].worker_service_account == "worker@aidash-fixture.iam.gserviceaccount.com" &&
      output.environments["test"].gcip.runtime_service_account == "server@aidash-fixture.iam.gserviceaccount.com" &&
      output.environments["test"].namespace == "aidash-test" && output.environments["test"].node_pool == "aidash-test-aaaaaaaaaaaa" &&
      output.environments["test"].hostname == "test.aidash.run" && output.environments["test"].runtime_secret == "aidash-test-aaaaaaaaaaaa-runtime"
    )
    error_message = "Each environment exposes its namespace, pool and distinct server/worker identities."
  }
  assert {
    condition = (
      google_project_iam_member.nodes.role == "roles/container.defaultNodeServiceAccount" &&
      google_project_iam_member.nodes.member == "serviceAccount:aidash-gke-nodes@aidash-fixture.iam.gserviceaccount.com" &&
      google_project_iam_member.nodes.project == var.project_id && length(google_project_iam_member.nodes.condition) == 0 &&
      google_artifact_registry_repository_iam_member.nodes.role == "roles/artifactregistry.reader" && google_artifact_registry_repository_iam_member.nodes.repository == "aidash" &&
      google_artifact_registry_repository_iam_member.nodes.member == "serviceAccount:aidash-gke-nodes@aidash-fixture.iam.gserviceaccount.com" &&
      google_kms_crypto_key_iam_member.broker_signer["test"].member != "serviceAccount:aidash-gke-nodes@aidash-fixture.iam.gserviceaccount.com" &&
      google_kms_crypto_key_iam_member.tenant_secret_signer["test"].member != "serviceAccount:aidash-gke-nodes@aidash-fixture.iam.gserviceaccount.com"
    )
    error_message = "The node identity holds only GKE's node role and release image pulls."
  }
  assert {
    condition = (
      google_service_account_iam_member.nodes_deploy.service_account_id == google_service_account.nodes[0].name &&
      google_service_account_iam_member.nodes_deploy.role == "roles/iam.serviceAccountUser" &&
      google_service_account_iam_member.nodes_deploy.member == "serviceAccount:${var.deploy_service_account}" &&
      google_container_cluster.aidash.node_config[0].service_account == google_service_account.nodes[0].email &&
      google_container_node_pool.system.node_config[0].service_account == google_service_account.nodes[0].email
    )
    error_message = "Deploy must act as the node identity to create node pools; no pool uses the Compute default identity."
  }
  assert {
    condition = (
      google_container_node_pool.system.node_count == 1 &&
      google_container_node_pool.system.node_config[0].machine_type == "e2-standard-2" &&
      google_container_node_pool.system.node_config[0].labels == tomap({ "aidash.run/pool" = "system" }) &&
      length(google_container_node_pool.system.node_config[0].taint) == 0
    )
    error_message = "A running environment needs the untainted E2 system node."
  }
  assert {
    condition     = output.environments["test"].provider_credentials.broker == module.credential_broker["test"].worker_configuration && output.environments["test"].provider_credentials.tenant_secret_broker == module.tenant_secret_broker["test"].server_configuration && output.tenant_secret_brokers["test"] == module.tenant_secret_broker["test"].server_configuration && output.environments["test"].provider_credentials.store.byok_project_id == var.byok_project_id && output.environments["test"].provider_credentials.store.environment_id == "test" && output.environments["test"].provider_credentials.broker.endpoint == "https://broker.run.app/api/v1" && output.environments["test"].provider_credentials.tenant_secret_broker.endpoint == "https://broker.run.app" && output.environments["test"].provider_credentials.tenant_secret_broker.audience == "test-tsec" && output.environments["test"].provider_credentials.tenant_secret_broker.issuer == "aidash-server" && output.environments["test"].provider_credentials.tenant_secret_broker.kid == "projects/aidash-fixture/locations/us-central1/keyRings/aidash-test-capability/cryptoKeys/tenant-secret/cryptoKeyVersions/1"
    error_message = "Environment output must carry the Store, the worker broker and the bare-endpoint Tenant Secret broker with its own audience."
  }
}

run "dns_requires_published_running_address" {
  command = plan
  variables {
    environments = {
      test = {
        kind        = "test"
        incarnation = "aaaaaaaaaaaa"
        generation  = 1
        running     = true
        published   = true
        spot        = true
        address     = "203.0.113.10"
      }
      pr-7 = {
        kind           = "pr"
        hostname_token = "00000000000000000000000000000001"
        incarnation    = "bbbbbbbbbbbb"
        generation     = 1
        running        = true
        published      = true
        spot           = true
      }
      develop = {
        kind           = "develop"
        hostname_token = "00000000000000000000000000000002"
        incarnation    = "cccccccccccc"
        generation     = 1
        running        = false
        published      = false
        spot           = false
        address        = "203.0.113.11"
      }
    }
  }
  assert {
    condition = (
      keys(cloudflare_dns_record.environment) == ["test"] &&
      cloudflare_dns_record.environment["test"].content == "203.0.113.10" &&
      cloudflare_dns_record.environment["test"].name == "test.aidash.run" &&
      cloudflare_dns_record.environment["test"].type == "A" && !cloudflare_dns_record.environment["test"].proxied
    )
    error_message = "DNS points at the LoadBalancer address only while published and running."
  }
  assert {
    condition     = google_container_node_pool.system.node_count == 1
    error_message = "Any running environment keeps one system node."
  }
}

run "stopped_retains_environment_without_dns_or_nodes" {
  command = plan
  variables {
    environments = {
      test = {
        kind        = "test"
        incarnation = "aaaaaaaaaaaa"
        generation  = 1
        running     = false
        published   = false
        spot        = true
        address     = "203.0.113.10"
      }
    }
  }
  assert {
    condition     = length(module.environment) == 1 && length(cloudflare_dns_record.environment) == 0 && google_container_node_pool.system.node_count == 0
    error_message = "Stopping keeps the environment's resources while withdrawing DNS and every node."
  }
  assert {
    condition     = output.managed_configuration["test"].nodes == 1 && output.managed_configuration["test"].machine_type == "n2-standard-4" && output.managed_configuration["test"].release_sha == null
    error_message = "Omitted sizing uses one N2 node by default."
  }
}

run "no_broker_in_preview" {
  command = plan
  variables {
    environments = {
      pr-137 = {
        kind           = "pr"
        hostname_token = "00000000000000000000000000000003"
        incarnation    = "aaaaaaaaaaaa"
        generation     = 1
        running        = false
        published      = false
        spot           = true
      }
    }
    credential_brokers = {
      pr-137 = {
        enabled                                    = true
        byok_project_id                            = "aidash-byok-fixture"
        secret_prefix                              = "aidash-pr-137-cred-"
        broker_service_account_email               = "aidash-pr-137-broker@aidash-fixture.iam.gserviceaccount.com"
        signing_key_id                             = "projects/aidash-fixture/locations/us-central1/keyRings/aidash-pr-137-capability/cryptoKeys/capability"
        tenant_secret_broker_service_account_email = "aidash-pr-137-tsec@aidash-fixture.iam.gserviceaccount.com"
        tenant_secret_signing_key_id               = "projects/aidash-fixture/locations/us-central1/keyRings/aidash-pr-137-capability/cryptoKeys/tenant-secret"
      }
    }
  }
  expect_failures = [var.credential_brokers]
}

run "broker_must_use_the_environment_store_project" {
  command = plan
  variables {
    environments = { test = {
      kind        = "test"
      incarnation = "aaaaaaaaaaaa"
      generation  = 1
      running     = false
      published   = false
      spot        = true
    } }
    credential_brokers = {
      test = {
        enabled                                    = true
        byok_project_id                            = "aidash-byok-other"
        secret_prefix                              = "aidash-test-cred-"
        broker_service_account_email               = "aidash-test-broker@aidash-fixture.iam.gserviceaccount.com"
        signing_key_id                             = "projects/aidash-fixture/locations/us-central1/keyRings/aidash-test-capability/cryptoKeys/capability"
        tenant_secret_broker_service_account_email = "aidash-test-tsec@aidash-fixture.iam.gserviceaccount.com"
        tenant_secret_signing_key_id               = "projects/aidash-fixture/locations/us-central1/keyRings/aidash-test-capability/cryptoKeys/tenant-secret"
      }
    }
  }
  expect_failures = [var.credential_brokers]
}

run "broker_needs_an_approved_digest" {
  command = plan
  variables {
    broker_image_lock_file = "broker-image.json"
    environments = { test = {
      kind        = "test"
      incarnation = "aaaaaaaaaaaa"
      generation  = 1
      running     = false
      published   = false
      spot        = true
    } }
    credential_brokers = {
      test = {
        enabled                                    = true
        byok_project_id                            = "aidash-byok-fixture"
        secret_prefix                              = "aidash-test-cred-"
        broker_service_account_email               = "aidash-test-broker@aidash-fixture.iam.gserviceaccount.com"
        signing_key_id                             = "projects/aidash-fixture/locations/us-central1/keyRings/aidash-test-capability/cryptoKeys/capability"
        tenant_secret_broker_service_account_email = "aidash-test-tsec@aidash-fixture.iam.gserviceaccount.com"
        tenant_secret_signing_key_id               = "projects/aidash-fixture/locations/us-central1/keyRings/aidash-test-capability/cryptoKeys/tenant-secret"
      }
    }
  }
  expect_failures = [var.credential_brokers]
}

run "no_production" {
  command = plan
  variables {
    environments = {
      production = {
        kind        = "production"
        incarnation = "aaaaaaaaaaaa"
        generation  = 1
        running     = true
        published   = false
        spot        = false
      }
    }
  }
  expect_failures = [var.environments]
}

run "random_preview_hostnames_follow_incarnation_tokens" {
  command = plan
  variables {
    environments = {
      develop = {
        kind           = "develop"
        hostname_token = "0123456789abcdef0123456789abcdef"
        incarnation    = "aaaaaaaaaaaa"
        generation     = 1
        running        = true
        published      = true
        spot           = false
        address        = "203.0.113.20"
      }
      pr-7 = {
        kind           = "pr"
        hostname_token = "abcdef0123456789abcdef0123456789"
        incarnation    = "bbbbbbbbbbbb"
        generation     = 1
        running        = true
        published      = true
        spot           = true
        address        = "203.0.113.21"
      }
    }
  }
  assert {
    condition = (
      cloudflare_dns_record.environment["develop"].name == "0123456789abcdef0123456789abcdef.preview.aidash.run" &&
      cloudflare_dns_record.environment["pr-7"].name == "abcdef0123456789abcdef0123456789.preview.aidash.run" &&
      output.environments.develop.gcip.public_origin == "https://0123456789abcdef0123456789abcdef.preview.aidash.run" &&
      output.managed_configuration.develop.hostname_token == "0123456789abcdef0123456789abcdef"
    )
    error_message = "Staging and PR DNS/auth origins must use their explicit persisted random host tokens."
  }
}
run "preview_tokens_cannot_alias_another_environment" {
  command = plan
  variables {
    environments = { for id in ["pr-7", "pr-8"] : id => {
      kind           = "pr"
      hostname_token = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
      incarnation    = "aaaaaaaaaaaa"
      generation     = 1
      running        = false
      published      = false
      spot           = true
    } }
  }
  expect_failures = [var.environments]
}

