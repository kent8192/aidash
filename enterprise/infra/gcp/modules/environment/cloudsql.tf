# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

// Externalized Object Storage (ADR 0276) and per-Environment Cloud SQL logical
// database and IAM database users (ADR 0277).

locals {
  database_name = "aidash_${replace(var.environment_id, "-", "_")}"
  // Cloud SQL PostgreSQL IAM service account usernames strip the .gserviceaccount.com suffix.
  cloudsql_role_accounts = {
    server    = google_service_account.workload["server"].email
    worker    = google_service_account.workload["worker"].email
    migration = google_service_account.migration.email
    egress    = google_service_account.egress.email
    runner    = google_service_account.runner.email
    preview   = google_service_account.preview.email
  }
  cloudsql_memory_job_accounts = local.memory_recovery_required ? {
    for role, account in google_service_account.memory_jobs : "memory_${role}" => account.email
  } : {}
  cloudsql_project_iam_accounts = merge(local.cloudsql_role_accounts, local.cloudsql_memory_job_accounts)
  cloudsql_iam_users = {
    for role, email in local.cloudsql_role_accounts : role => trimsuffix(email, ".gserviceaccount.com")
  }
}

resource "google_storage_bucket" "capabilities" {
  project                     = var.project_id
  name                        = "${local.memory_bucket_prefix}-capabilities"
  location                    = "US-CENTRAL1"
  uniform_bucket_level_access = true
  public_access_prevention    = "enforced"
  force_destroy               = var.deployment_tier != "production"
  labels                      = local.labels
}

resource "google_storage_bucket" "memory_ledger" {
  project                     = var.project_id
  name                        = "${local.memory_bucket_prefix}-memory-ledger"
  location                    = "US-CENTRAL1"
  uniform_bucket_level_access = true
  public_access_prevention    = "enforced"
  force_destroy               = var.deployment_tier != "production"
  labels                      = local.labels
  // Versioned independent revocation ledger (ADR 0083, ADR 0276).
  versioning { enabled = true }
}

resource "google_storage_bucket_iam_member" "capabilities_writers" {
  for_each = {
    server = google_service_account.workload["server"].email
    worker = google_service_account.workload["worker"].email
    runner = google_service_account.runner.email
  }
  bucket = google_storage_bucket.capabilities.name
  role   = "roles/storage.objectAdmin"
  member = "serviceAccount:${each.value}"
}

resource "google_storage_bucket_iam_member" "capabilities_preview_reader" {
  bucket = google_storage_bucket.capabilities.name
  role   = "roles/storage.objectViewer"
  member = "serviceAccount:${google_service_account.preview.email}"
}

resource "google_storage_bucket_iam_member" "memory_ledger_writers" {
  for_each = merge(google_service_account.workload, {
    migration = google_service_account.migration
  })
  bucket = google_storage_bucket.memory_ledger.name
  role   = "roles/storage.objectAdmin"
  member = "serviceAccount:${each.value.email}"
}

resource "google_storage_bucket_iam_member" "memory_ledger_job_readers" {
  for_each = local.memory_recovery_required ? google_service_account.memory_jobs : {}
  bucket   = google_storage_bucket.memory_ledger.name
  role     = "roles/storage.objectViewer"
  member   = "serviceAccount:${each.value.email}"
}

resource "google_sql_database" "environment" {
  count    = var.cloudsql != null ? 1 : 0
  project  = var.project_id
  instance = var.cloudsql.instance_name
  name     = local.database_name
}

resource "google_sql_user" "workload" {
  for_each = var.cloudsql != null ? local.cloudsql_iam_users : {}
  project  = var.project_id
  instance = var.cloudsql.instance_name
  name     = each.value
  type     = "CLOUD_IAM_SERVICE_ACCOUNT"
  // Only the dedicated migration principal receives Cloud SQL's managed
  // PostgreSQL admin role so `aidash setup-roles` can create aidash_* roles,
  // configure default privileges, transfer database ownership, and install
  // extensions (ADR 0277); runtime workloads remain unprivileged.
  database_roles = each.key == "migration" ? ["cloudsqlsuperuser"] : null
}

resource "google_sql_user" "memory_jobs" {
  for_each = var.cloudsql != null && local.memory_recovery_required ? google_service_account.memory_jobs : {}
  project  = var.project_id
  instance = var.cloudsql.instance_name
  name     = trimsuffix(each.value.email, ".gserviceaccount.com")
  type     = "CLOUD_IAM_SERVICE_ACCOUNT"
}

resource "google_project_iam_member" "cloudsql_client" {
  for_each = var.cloudsql != null ? local.cloudsql_project_iam_accounts : {}
  project  = var.project_id
  role     = "roles/cloudsql.client"
  member   = "serviceAccount:${each.value}"
}

resource "google_project_iam_member" "cloudsql_instance_user" {
  for_each = var.cloudsql != null ? local.cloudsql_project_iam_accounts : {}
  project  = var.project_id
  role     = "roles/cloudsql.instanceUser"
  member   = "serviceAccount:${each.value}"
}

output "storage" {
  value = {
    capabilities_bucket    = google_storage_bucket.capabilities.name
    memory_recovery_bucket = google_storage_bucket.memory_ledger.name
  }
}

output "cloudsql" {
  value = var.cloudsql != null ? {
    instance_name   = var.cloudsql.instance_name
    connection_name = var.cloudsql.connection_name
    private_ip      = var.cloudsql.private_ip
    database_name   = google_sql_database.environment[0].name
    iam_users = merge(local.cloudsql_iam_users, {
      owner               = local.cloudsql_iam_users["migration"]
      memoryRecovery      = try(trimsuffix(google_service_account.memory_jobs["backup"].email, ".gserviceaccount.com"), local.cloudsql_iam_users["migration"])
      memoryRecoveryPrune = try(trimsuffix(google_service_account.memory_jobs["prune"].email, ".gserviceaccount.com"), local.cloudsql_iam_users["migration"])
    })
  } : null
}
