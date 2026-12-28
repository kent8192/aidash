# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

mock_provider "google" {}

variables {
  project_id               = "aidash-fixture"
  state_bucket_name        = "aidash-fixture-state"
  release_bucket_name      = "aidash-fixture-releases"
  notification_bucket_name = "aidash-fixture-notifications"
}

run "shared_project_cannot_be_used_for_byok" {
  command = plan
  variables { byok_project_id = "aidash-fixture" }
  expect_failures = [var.byok_project_id]
}
