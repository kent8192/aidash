# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

// Bootstrap owns role definitions. Environment automation can provision only
// its named buckets and bucket bindings, without project IAM or role administration.
resource "google_project_iam_custom_role" "memory_bucket_create" {
  project     = var.project_id
  role_id     = "aidashMemoryBucketCreate"
  title       = "Aidash external bucket provisioning"
  permissions = ["storage.buckets.create", "storage.buckets.get", "storage.buckets.list"]
}
resource "google_project_iam_custom_role" "memory_bucket_configure" {
  project     = var.project_id
  role_id     = "aidashMemoryBucketConfigure"
  title       = "Aidash external bucket configuration"
  permissions = ["storage.buckets.get", "storage.buckets.update", "storage.buckets.getIamPolicy", "storage.buckets.setIamPolicy"]
}
resource "google_project_iam_member" "memory_bucket_create" {
  project = var.project_id
  role    = google_project_iam_custom_role.memory_bucket_create.name
  member  = "serviceAccount:${google_service_account.automation["deploy"].email}"
}
// The external storage buckets (`-capabilities` and `-memory-ledger`) that
// modules/environment/cloudsql.tf creates.
resource "google_project_iam_member" "external_storage_bucket_configure" {
  project = var.project_id
  role    = google_project_iam_custom_role.memory_bucket_configure.name
  member  = "serviceAccount:${google_service_account.automation["deploy"].email}"
  condition {
    title      = "only-aidash-external-storage-buckets"
    expression = "resource.name.startsWith('projects/_/buckets/${substr(var.project_id, 0, 20)}-aidash-') && (resource.name.endsWith('-capabilities') || resource.name.endsWith('-memory-ledger'))"
  }
}
// Nonproduction sets force_destroy = true on `-capabilities` and `-memory-ledger`
// so PR/test environments can tear down cleanly. Production never receives
// delete access.
resource "google_project_iam_custom_role" "external_storage_bucket_delete" {
  count       = var.deployment_tier != "production" ? 1 : 0
  project     = var.project_id
  role_id     = "aidashExternalStorageBucketDelete"
  title       = "Aidash nonproduction external storage bucket teardown"
  permissions = ["storage.buckets.delete", "storage.objects.list", "storage.objects.delete"]
}
resource "google_project_iam_member" "external_storage_bucket_delete" {
  count   = var.deployment_tier != "production" ? 1 : 0
  project = var.project_id
  role    = google_project_iam_custom_role.external_storage_bucket_delete[0].name
  member  = "serviceAccount:${google_service_account.automation["deploy"].email}"
  condition {
    title      = "only-nonprod-external-storage-teardown"
    expression = "resource.name.startsWith('projects/_/buckets/${substr(var.project_id, 0, 20)}-aidash-') && ((resource.type == 'storage.googleapis.com/Bucket' && (resource.name.endsWith('-capabilities') || resource.name.endsWith('-memory-ledger'))) || (resource.type == 'storage.googleapis.com/Object' && (resource.name.extract('projects/_/buckets/{bucket}/objects/').endsWith('-capabilities') || resource.name.extract('projects/_/buckets/{bucket}/objects/').endsWith('-memory-ledger'))))"
  }
}
