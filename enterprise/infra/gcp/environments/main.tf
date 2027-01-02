# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

locals {
  hostnames = { for id, e in var.environments : id => e.kind == "production" ? var.production_hostname : (
    contains(["develop", "pr"], e.kind) ? (
      e.legacy_hostname ? "${e.kind == "pr" ? "preview" : "develop"}.${var.domain}" : "${coalesce(e.hostname_token, "invalid")}.preview.${var.domain}"
    ) : "test.${var.domain}"
  ) }
}
module "environment" {
  source   = "../modules/environment"
  for_each = var.environments

  gcip_tenants         = var.gcip_tenants
  gcip_idp_secrets     = var.gcip_idp_secrets
  project_id           = var.project_id
  deployment_tier      = var.deployment_tier
  byok_project_id      = var.byok_project_id
  broker               = try(module.credential_broker[each.key].worker_configuration, null)
  tenant_secret_broker = try(module.tenant_secret_broker[each.key].server_configuration, null)
  environment_id       = each.key
  environment          = each.value
  hostname             = local.hostnames[each.key]
  node_service_account = local.node_service_account_email
  // Cluster attributes order node pools and Workload Identity grants after the
  // cluster and its identity pool exist.
  cluster = {
    name           = google_container_cluster.aidash.name
    location       = google_container_cluster.aidash.location
    workload_pool  = google_container_cluster.aidash.workload_identity_config[0].workload_pool
    node_locations = local.node_locations
    subnetwork     = length(var.egress_ip_groups) > 0 ? google_compute_subnetwork.aidash.id : null
  }
  cloudsql = {
    instance_name   = google_sql_database_instance.aidash.name
    connection_name = google_sql_database_instance.aidash.connection_name
    private_ip      = google_sql_database_instance.aidash.private_ip_address
  }
}

resource "cloudflare_dns_record" "environment" {
  for_each = { for id, e in var.environments : id => e if e.published && e.running && e.address != null }
  zone_id  = var.cloudflare_zone_id
  name     = module.environment[each.key].hostname
  type     = "A"
  content  = each.value.address
  ttl      = 60
  proxied  = false
  comment  = "Aidash ${each.key}; managed by Terraform"
}

output "environments" {
  value = { for id, m in module.environment : id => {
    namespace                 = m.namespace
    node_pool                 = m.node_pool
    hostname                  = m.hostname
    runtime_secret            = m.runtime_secret
    workload_root             = lookup(var.workload_roots, id, null)
    server_service_account    = m.server_service_account
    worker_service_account    = m.worker_service_account
    migration_service_account = m.migration_service_account
    egress_service_account    = m.egress_service_account
    runner_service_account    = m.runner_service_account
    preview_service_account   = m.preview_service_account
    byok_project_id           = m.byok_project_id
    secret_prefix             = m.secret_prefix
    provider_credentials      = m.provider_credentials
    gcip                      = m.gcip
    storage                   = m.storage
    cloudsql                  = m.cloudsql
    egress_shared             = try(var.egress_ip_groups["shared"].environments[id], null)
    egress_ip_groups          = { for group, config in var.egress_ip_groups : group => config.environments[id] if group != "shared" && contains(keys(config.environments), id) }
  } }
}

output "managed_configuration" {
  description = "Non-secret last applied intent used to recover after a controller interruption."
  value       = var.environments
}

output "byok_project_id" { value = var.byok_project_id }
output "secret_prefix" { value = { for id, m in module.environment : id => m.secret_prefix } }

# Server and migration KSAs hold signing permission on the Workload root;
# worker, gateways, runner, preview, and node GSAs do not.
resource "google_kms_crypto_key_iam_member" "workload_signer" {
  for_each      = { for id, root in var.workload_roots : id => root if contains(keys(module.environment), id) }
  crypto_key_id = split("/cryptoKeyVersions/", each.value.kms_version)[0]
  role          = "roles/cloudkms.signer"
  member        = "serviceAccount:${module.environment[each.key].server_service_account}"
}

resource "google_kms_crypto_key_iam_member" "migration_workload_signer" {
  for_each      = { for id, root in var.workload_roots : id => root if contains(keys(module.environment), id) }
  crypto_key_id = split("/cryptoKeyVersions/", each.value.kms_version)[0]
  role          = "roles/cloudkms.signer"
  member        = "serviceAccount:${module.environment[each.key].migration_service_account}"
}
