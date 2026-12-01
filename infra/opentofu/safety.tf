# Declarative GCP Cost & Operations Safety Stack for World Wide RAM
#
# Provisions:
#   1. Private GCS bucket for GCE image staging & function archives (`public_access_prevention = "enforced"`)
#   2. Cloud Monitoring email notification channel + real-time alerts:
#        - VM network egress spike (> 500 KB/s sustained 5m; normal ~46 KB/s)
#        - GCS Nix cache egress spike (> 50 MB / 5m)
#        - HTTPS Uptime Check on https://worldwideram.com/metrics (`orbit_heartbeat_alive 1`)
#   3. Two-tier Cloud Billing Budgets:
#        - Heads-up budget ($100/mo): warnings at 50%, 80%, 100% actual & 100% forecast
#        - Runaway kill-switch budget ($1,000/mo): warnings at 25%, 50%, 75%, 90%, 100%
#          wired via Pub/Sub -> Cloud Functions Gen2 (`orbit-billing-killswitch`), which
#          stops all RUNNING VMs and strips public `allUsers` from the Nix cache bucket
#          ONLY when actual spend >= $1,000.

data "google_project" "current" {}

# Strictly private bucket for GCE image tarballs, Cloud Function bundles & versioned OpenTofu state (ZERO public access)
resource "google_storage_bucket" "gce_images" {
  name                        = "${var.project_id}-gce-images"
  location                    = "US"
  uniform_bucket_level_access = true
  public_access_prevention    = "enforced"
  force_destroy               = true

  versioning {
    enabled = true
  }
}

# ── Cloud Monitoring Notification Channel ────────────────────────────────────

resource "google_monitoring_notification_channel" "email" {
  count        = var.alert_email != "" ? 1 : 0
  display_name = "ORBIT Operator Email (${var.alert_email})"
  type         = "email"
  labels = {
    email_address = var.alert_email
  }
}

# ── Real-Time Egress & Uptime Alerts (catches issues in minutes, not 24h) ────

resource "google_monitoring_alert_policy" "vm_egress_spike" {
  count        = var.alert_email != "" ? 1 : 0
  display_name = "ORBIT VM Network Egress Spike (> 500 KB/s)"
  combiner     = "OR"

  conditions {
    display_name = "VM sent bytes rate > 500 KB/s for 5m"
    condition_threshold {
      filter          = "metric.type=\"compute.googleapis.com/instance/network/sent_bytes_count\" AND resource.type=\"gce_instance\""
      comparison      = "COMPARISON_GT"
      threshold_value = 500000
      duration        = "300s"

      aggregations {
        alignment_period   = "300s"
        per_series_aligner = "ALIGN_RATE"
      }
    }
  }

  notification_channels = [google_monitoring_notification_channel.email[0].id]

  alert_strategy {
    auto_close = "1800s"
  }

  documentation {
    content   = "An ORBIT VM exceeded 500 KB/s sustained network egress for 5 minutes (baseline is ~46 KB/s). Check for duplicate Ring 2 waves, HTTP flood on Iowa, or runaway loops."
    mime_type = "text/markdown"
  }
}

resource "google_monitoring_alert_policy" "gcs_egress_spike" {
  count        = var.alert_email != "" ? 1 : 0
  display_name = "ORBIT GCS Nix Cache Egress Spike (> 50 MB / 5m)"
  combiner     = "OR"

  conditions {
    display_name = "GCS Nix cache sent bytes > 50 MB in 5m"
    condition_threshold {
      filter          = "metric.type=\"storage.googleapis.com/network/sent_bytes_count\" AND resource.type=\"gcs_bucket\" AND resource.label.bucket_name=\"${google_storage_bucket.nix_cache.name}\""
      comparison      = "COMPARISON_GT"
      threshold_value = 52428800
      duration        = "0s"

      aggregations {
        alignment_period   = "300s"
        per_series_aligner = "ALIGN_DELTA"
      }
    }
  }

  notification_channels = [google_monitoring_notification_channel.email[0].id]

  alert_strategy {
    auto_close = "1800s"
  }

  documentation {
    content   = "Public Nix cache bucket `${google_storage_bucket.nix_cache.name}` served more than 50 MB in 5 minutes. Verify whether a NixOS OTA deploy is running or if external scraping is hitting GCS."
    mime_type = "text/markdown"
  }
}

resource "google_monitoring_uptime_check_config" "observatory" {
  count        = var.alert_email != "" && var.domain != "" ? 1 : 0
  display_name = "ORBIT Observatory HTTPS Heartbeat (${var.domain})"
  timeout      = "10s"
  period       = "300s"

  http_check {
    path         = "/metrics"
    port         = 443
    use_ssl      = true
    validate_ssl = true
  }

  monitored_resource {
    type = "uptime_url"
    labels = {
      project_id = var.project_id
      host       = var.domain
    }
  }

  content_matchers {
    content = "orbit_heartbeat_alive 1"
    matcher = "CONTAINS_STRING"
  }
}

resource "google_monitoring_alert_policy" "uptime_down" {
  count        = var.alert_email != "" && var.domain != "" ? 1 : 0
  display_name = "ORBIT Planetary Heartbeat Down (${var.domain})"
  combiner     = "OR"

  conditions {
    display_name = "Uptime check failed from >1 probe for 5m"
    condition_threshold {
      filter          = "metric.type=\"monitoring.googleapis.com/uptime_check/check_passed\" AND resource.type=\"uptime_url\" AND metric.label.check_id=\"${google_monitoring_uptime_check_config.observatory[0].uptime_check_id}\""
      comparison      = "COMPARISON_GT"
      threshold_value = 1
      duration        = "300s"

      aggregations {
        alignment_period     = "300s"
        per_series_aligner   = "ALIGN_NEXT_OLDER"
        cross_series_reducer = "REDUCE_COUNT_FALSE"
        group_by_fields      = ["resource.label.*"]
      }
    }
  }

  notification_channels = [google_monitoring_notification_channel.email[0].id]

  alert_strategy {
    auto_close = "1800s"
  }

  documentation {
    content   = "https://${var.domain}/metrics failed or reported `orbit_heartbeat_alive 0` across multiple global probes for 5 minutes."
    mime_type = "text/markdown"
  }
}

# ── Runaway Billing Kill-Switch (Pub/Sub + Cloud Functions Gen2) ─────────────

locals {
  enable_billing_safety = var.billing_account_id != "" && var.alert_email != ""
}

resource "google_pubsub_topic" "billing_killswitch" {
  count = local.enable_billing_safety ? 1 : 0
  name  = "orbit-billing-killswitch"
}

resource "google_pubsub_topic_iam_member" "billing_publisher" {
  count  = local.enable_billing_safety ? 1 : 0
  topic  = google_pubsub_topic.billing_killswitch[0].name
  role   = "roles/pubsub.publisher"
  member = "serviceAccount:billing-budget-alert@system.gserviceaccount.com"
}

resource "google_service_account" "billing_killswitch" {
  count        = local.enable_billing_safety ? 1 : 0
  account_id   = "orbit-billing-killswitch"
  display_name = "ORBIT Runaway Billing Kill-Switch (least privilege)"
}

resource "google_project_iam_member" "killswitch_compute_stop" {
  count   = local.enable_billing_safety ? 1 : 0
  project = var.project_id
  role    = "roles/compute.instanceAdmin.v1"
  member  = "serviceAccount:${google_service_account.billing_killswitch[0].email}"
}

resource "google_storage_bucket_iam_member" "killswitch_bucket_lockdown" {
  count  = local.enable_billing_safety ? 1 : 0
  bucket = google_storage_bucket.nix_cache.name
  role   = "roles/storage.admin"
  member = "serviceAccount:${google_service_account.billing_killswitch[0].email}"
}

resource "google_project_iam_member" "killswitch_log_writer" {
  count   = local.enable_billing_safety ? 1 : 0
  project = var.project_id
  role    = "roles/logging.logWriter"
  member  = "serviceAccount:${google_service_account.billing_killswitch[0].email}"
}

resource "google_project_iam_member" "killswitch_eventarc" {
  count   = local.enable_billing_safety ? 1 : 0
  project = var.project_id
  role    = "roles/eventarc.eventReceiver"
  member  = "serviceAccount:${google_service_account.billing_killswitch[0].email}"
}

resource "google_project_iam_member" "killswitch_service_usage" {
  count   = local.enable_billing_safety ? 1 : 0
  project = var.project_id
  role    = "roles/serviceusage.serviceUsageConsumer"
  member  = "serviceAccount:${google_service_account.billing_killswitch[0].email}"
}

data "archive_file" "killswitch_zip" {
  count       = local.enable_billing_safety ? 1 : 0
  type        = "zip"
  output_path = "${path.module}/.terraform-killswitch.zip"

  source {
    content  = file("${path.module}/../billing-killswitch/index.js")
    filename = "index.js"
  }

  source {
    content  = file("${path.module}/../billing-killswitch/package.json")
    filename = "package.json"
  }
}

resource "google_storage_bucket_object" "killswitch_archive" {
  count  = local.enable_billing_safety ? 1 : 0
  name   = "functions/billing-killswitch-${data.archive_file.killswitch_zip[0].output_md5}.zip"
  bucket = google_storage_bucket.gce_images.name
  source = data.archive_file.killswitch_zip[0].output_path
}

resource "google_cloudfunctions2_function" "billing_killswitch" {
  count       = local.enable_billing_safety ? 1 : 0
  name        = "orbit-billing-killswitch"
  location    = "us-central1"
  description = "Emergency circuit breaker: stops all VMs & locks down public GCS if actual monthly spend >= ${var.killswitch_budget_usd} USD"

  build_config {
    runtime     = "nodejs22"
    entry_point = "billingKillswitch"
    source {
      storage_source {
        bucket = google_storage_bucket.gce_images.name
        object = google_storage_bucket_object.killswitch_archive[0].name
      }
    }
  }

  service_config {
    max_instance_count    = 1
    available_memory      = "256M"
    timeout_seconds       = 60
    service_account_email = google_service_account.billing_killswitch[0].email
    environment_variables = {
      GCP_PROJECT_ID     = var.project_id
      NIX_CACHE_BUCKET   = google_storage_bucket.nix_cache.name
      KILL_THRESHOLD_USD = tostring(var.killswitch_budget_usd)
    }
  }

  event_trigger {
    trigger_region        = "us-central1"
    event_type            = "google.cloud.pubsub.topic.v1.messagePublished"
    pubsub_topic          = google_pubsub_topic.billing_killswitch[0].id
    retry_policy          = "RETRY_POLICY_RETRY"
    service_account_email = google_service_account.billing_killswitch[0].email
  }

  depends_on = [
    google_project_iam_member.killswitch_eventarc,
    google_project_iam_member.killswitch_service_usage,
    google_project_iam_member.killswitch_log_writer,
    google_project_iam_member.killswitch_compute_stop,
    google_storage_bucket_iam_member.killswitch_bucket_lockdown,
  ]
}

resource "google_cloud_run_service_iam_member" "killswitch_invoker" {
  count    = local.enable_billing_safety ? 1 : 0
  project  = var.project_id
  location = "us-central1"
  service  = google_cloudfunctions2_function.billing_killswitch[0].name
  role     = "roles/run.invoker"
  member   = "serviceAccount:${google_service_account.billing_killswitch[0].email}"
}

# ── Two-Tier Cloud Billing Budgets ───────────────────────────────────────────

# Tier 1: Early Heads-Up Warnings ($100/mo default: $50, $80, $100 actual + $100 forecast)
resource "google_billing_budget" "headsup" {
  count           = local.enable_billing_safety ? 1 : 0
  billing_account = var.billing_account_id
  display_name    = "ORBIT Heads-Up Budget (${var.headsup_budget_usd} USD/mo)"

  budget_filter {
    projects = ["projects/${data.google_project.current.number}"]
  }

  amount {
    specified_amount {
      currency_code = "USD"
      units         = tostring(var.headsup_budget_usd)
    }
  }

  threshold_rules {
    threshold_percent = 0.5
    spend_basis       = "CURRENT_SPEND"
  }
  threshold_rules {
    threshold_percent = 0.8
    spend_basis       = "CURRENT_SPEND"
  }
  threshold_rules {
    threshold_percent = 1.0
    spend_basis       = "CURRENT_SPEND"
  }
  threshold_rules {
    threshold_percent = 1.0
    spend_basis       = "FORECASTED_SPEND"
  }

  all_updates_rule {
    monitoring_notification_channels = [google_monitoring_notification_channel.email[0].id]
    disable_default_iam_recipients   = false
  }
}

# Tier 2: Runaway Kill-Switch ($1,000/mo default: heads-up at $250/$500/$750/$900, KILL at >=$1,000 actual)
resource "google_billing_budget" "killswitch" {
  count           = local.enable_billing_safety ? 1 : 0
  billing_account = var.billing_account_id
  display_name    = "ORBIT Runaway Kill-Switch (${var.killswitch_budget_usd} USD/mo)"

  budget_filter {
    projects = ["projects/${data.google_project.current.number}"]
  }

  amount {
    specified_amount {
      currency_code = "USD"
      units         = tostring(var.killswitch_budget_usd)
    }
  }

  threshold_rules {
    threshold_percent = 0.25
    spend_basis       = "CURRENT_SPEND"
  }
  threshold_rules {
    threshold_percent = 0.5
    spend_basis       = "CURRENT_SPEND"
  }
  threshold_rules {
    threshold_percent = 0.75
    spend_basis       = "CURRENT_SPEND"
  }
  threshold_rules {
    threshold_percent = 0.9
    spend_basis       = "CURRENT_SPEND"
  }
  threshold_rules {
    threshold_percent = 1.0
    spend_basis       = "CURRENT_SPEND"
  }

  all_updates_rule {
    pubsub_topic                     = google_pubsub_topic.billing_killswitch[0].id
    schema_version                   = "1.0"
    monitoring_notification_channels = [google_monitoring_notification_channel.email[0].id]
    disable_default_iam_recipients   = false
  }

  depends_on = [
    google_pubsub_topic_iam_member.billing_publisher,
    google_cloudfunctions2_function.billing_killswitch,
  ]
}
