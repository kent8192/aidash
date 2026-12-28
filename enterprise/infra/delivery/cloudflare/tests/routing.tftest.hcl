# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

mock_provider "cloudflare" {
  mock_data "cloudflare_zone" {
    defaults = { name = "aidash.run", account = { id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" }, status = "active" }
  }
  mock_data "cloudflare_email_sending_subdomain" {
    defaults = { id = "cccccccccccccccccccccccccccccccc", name = "aidash.run", enabled = true }
  }
  mock_data "cloudflare_email_routing_settings" {
    defaults = { name = "aidash.run", enabled = true, status = "ready" }
  }
  mock_data "cloudflare_email_routing_address" {
    defaults = { email = "private@example.net", verified = "2026-10-12T00:00:00Z" }
  }
}
variables {
  account_id             = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
  zone_id                = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
  destination_address_id = "dddddddddddddddddddddddddddddddd"
  destination_email      = "private@example.net"
  sending_subdomain_id   = "cccccccccccccccccccccccccccccccc"
}

run "refuse_unverified_destination" {
  command = plan
  override_data {
    target = data.cloudflare_email_routing_address.verified
    values = { email = "private@example.net", verified = null }
  }
  expect_failures = [data.cloudflare_email_routing_address.verified]
}

run "refuse_zone_in_another_account" {
  command = plan
  override_data {
    target = data.cloudflare_zone.existing
    values = { name = "aidash.run", account = { id = "ffffffffffffffffffffffffffffffff" }, status = "active" }
  }
  expect_failures = [data.cloudflare_zone.existing]
}

