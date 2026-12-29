# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

// Cloud SQL for PostgreSQL 17 over Private IP (ADR 0277).
// Production runs a dedicated Regional HA instance. Nonproduction Environments
// (develop, test, pr-N) share one always-on Zonal instance with isolated
// logical databases and IAM database users per Environment.

resource "google_compute_global_address" "private_service_access" {
  name          = "aidash-cloudsql-private-ip"
  purpose       = "VPC_PEERING"
  address_type  = "INTERNAL"
  prefix_length = 20
  network       = google_compute_network.aidash.id
}

resource "google_service_networking_connection" "private_vpc_connection" {
  network                 = google_compute_network.aidash.id
  service                 = "servicenetworking.googleapis.com"
  reserved_peering_ranges = [google_compute_global_address.private_service_access.name]
}

resource "google_sql_database_instance" "aidash" {
  name                = "aidash-${var.deployment_tier}"
  project             = var.project_id
  region              = "us-central1"
  database_version    = "POSTGRES_17"
  deletion_protection = true

  settings {
    tier              = var.deployment_tier == "production" ? "db-custom-2-8192" : "db-custom-2-4096"
    availability_type = var.deployment_tier == "production" ? "REGIONAL" : "ZONAL"
    // Never toggle activation_policy for idle shutdown (ADR 0276, ADR 0277).
    activation_policy = "ALWAYS"
    disk_type         = "PD_SSD"
    disk_autoresize   = true

    ip_configuration {
      ipv4_enabled                                  = false
      private_network                               = google_compute_network.aidash.id
      enable_private_path_for_google_cloud_services = true
      ssl_mode                                      = "ENCRYPTED_ONLY"
    }

    database_flags {
      name  = "cloudsql.iam_authentication"
      value = "on"
    }

    backup_configuration {
      enabled                        = true
      point_in_time_recovery_enabled = var.deployment_tier == "production"
      start_time                     = "03:00"
      backup_retention_settings {
        retained_backups = var.deployment_tier == "production" ? 30 : 7
        retention_unit   = "COUNT"
      }
    }

    user_labels = {
      application = "aidash"
      lifecycle   = var.deployment_tier
    }
  }

  lifecycle { prevent_destroy = true }

  depends_on = [google_service_networking_connection.private_vpc_connection]
}

output "cloudsql" {
  value = {
    instance_name     = google_sql_database_instance.aidash.name
    connection_name   = google_sql_database_instance.aidash.connection_name
    private_ip        = google_sql_database_instance.aidash.private_ip_address
    availability_type = google_sql_database_instance.aidash.settings[0].availability_type
    activation_policy = google_sql_database_instance.aidash.settings[0].activation_policy
  }
}
