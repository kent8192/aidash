# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

mock_provider "cloudflare" {
  mock_data "cloudflare_zone" {
    defaults = { zone_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", name = "aidashusercontent.app", account = { id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }, status = "active" }
  }
}
variables {
  account_id           = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  zone_id              = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
  psl_pull_request_url = "https://github.com/publicsuffix/list/pull/1234"
}

run "refuse_another_zone" {
  command = plan
  override_data {
    target = data.cloudflare_zone.existing
    values = { zone_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", name = "aidash.run", account = { id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }, status = "active" }
  }
  expect_failures = [data.cloudflare_zone.existing]
}
