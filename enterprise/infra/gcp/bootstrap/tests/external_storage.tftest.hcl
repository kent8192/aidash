# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

mock_provider "google" {
  mock_resource "google_service_account" {
    defaults = { name = "projects/aidash-fixture/serviceAccounts/fixture@aidash-fixture.iam.gserviceaccount.com", email = "fixture@aidash-fixture.iam.gserviceaccount.com" }
  }
}
variables {
  project_id               = "aidash-fixture"
  state_bucket_name        = "aidash-fixture-state"
  release_bucket_name      = "aidash-fixture-releases"
  notification_bucket_name = "aidash-fixture-notifications"
}
run "automation_configures_and_tears_down_only_the_external_storage_buckets" {
  command = plan
  assert {
    condition = (
      !contains(google_project_iam_custom_role.memory_bucket_create.permissions, "storage.buckets.delete") &&
      !contains(google_project_iam_custom_role.memory_bucket_configure.permissions, "storage.buckets.delete") &&
      strcontains(google_project_iam_member.external_storage_bucket_configure.condition[0].expression, "projects/_/buckets/aidash-fixture-aidash-") &&
      strcontains(google_project_iam_member.external_storage_bucket_configure.condition[0].expression, "-capabilities") &&
      strcontains(google_project_iam_member.external_storage_bucket_configure.condition[0].expression, "-memory-ledger") &&
      toset(google_project_iam_custom_role.external_storage_bucket_delete[0].permissions) == toset(["storage.buckets.delete", "storage.objects.list", "storage.objects.delete"]) &&
      strcontains(google_project_iam_member.external_storage_bucket_delete[0].condition[0].expression, "resource.type == 'storage.googleapis.com/Bucket'") &&
      strcontains(google_project_iam_member.external_storage_bucket_delete[0].condition[0].expression, "resource.type == 'storage.googleapis.com/Object'") &&
      strcontains(google_project_iam_member.external_storage_bucket_delete[0].condition[0].expression, "resource.name.extract('projects/_/buckets/{bucket}/objects/').endsWith('-capabilities')") &&
      strcontains(google_project_iam_member.external_storage_bucket_delete[0].condition[0].expression, "resource.name.extract('projects/_/buckets/{bucket}/objects/').endsWith('-memory-ledger')") &&
      !strcontains(google_project_iam_member.external_storage_bucket_delete[0].condition[0].expression, ".matches(")
    )
    error_message = "Automation creates and configures the -capabilities and -memory-ledger buckets, and deletes them only in nonproduction."
  }
}
run "production_never_grants_bucket_deletion" {
  command   = apply
  state_key = "production-buckets"
  variables {
    deployment_tier               = "production"
    nonproduction_project_id      = "aidash-nonproduction-fixture"
    nonproduction_state_bucket    = "aidash-nonproduction-state"
    staging_release_bucket        = "aidash-nonproduction-releases"
    production_monitoring_enabled = true
  }
  assert {
    condition = (
      length(google_project_iam_custom_role.external_storage_bucket_delete) == 0 &&
      length(google_project_iam_member.external_storage_bucket_delete) == 0 &&
      strcontains(google_project_iam_member.external_storage_bucket_configure.condition[0].expression, "-capabilities") &&
      strcontains(google_project_iam_member.external_storage_bucket_configure.condition[0].expression, "-memory-ledger")
    )
    error_message = "Production automation configures the external storage buckets and never deletes one."
  }
}
