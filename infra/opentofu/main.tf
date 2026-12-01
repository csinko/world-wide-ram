# OpenTofu IaC for 100% Declarative NixOS ORBIT on Google Cloud Platform (GCP Premium Tier)
#
# Provisions:
#   - 1 Global VPC spanning 4 continents over Google's private subsea fiber network
#   - Strict zero-public-UDP, zero-SSH firewalls (TCP 80/443 only to 0.0.0.0/0; UDP strictly internal VPC + operator /32)
#   - 1 Signed Nix Binary Cache + GCE Image bucket (GCS)
#   - 4 Custom Declarative NixOS GCE Images (iowa, frankfurt, tokyo, sydney) — ZERO bash startup scripts!
#   - 4 Static External PREMIUM IPs + 4 Static Internal VPC IPs (10.x.0.10)
#   - 1 Dedicated 10 GB Persistent Disk strictly for Caddy TLS certs (/var/lib/caddy; 0 B of AoC/web state)

terraform {
  required_version = ">= 1.6.0"
  backend "gcs" {
    bucket = "world-wide-ram-gce-images"
    prefix = "tfstate/orbit"
  }
  required_providers {
    google = {
      source  = "hashicorp/google"
      version = "~> 6.0"
    }
    archive = {
      source  = "hashicorp/archive"
      version = "~> 2.4"
    }
  }
}

provider "google" {
  project               = var.project_id
  region                = "us-central1"
  billing_project       = var.project_id
  user_project_override = true
}

locals {
  iowa_internal_ip = "10.128.0.10"
  reflectors = {
    frankfurt = { region = "europe-west3", zone = "europe-west3-a", region_id = 1, port = 9101, internal_ip = "10.156.0.10" }
    tokyo     = { region = "asia-northeast1", zone = "asia-northeast1-a", region_id = 2, port = 9102, internal_ip = "10.146.0.10" }
    sydney    = { region = "australia-southeast1", zone = "australia-southeast1-a", region_id = 3, port = 9103, internal_ip = "10.152.0.10" }
  }
}

# Signed PRIVATE Nix binary cache bucket (ZERO public access once nix_cache_public = false)
resource "google_storage_bucket" "nix_cache" {
  name                        = "${var.project_id}-nix-cache"
  location                    = "US"
  uniform_bucket_level_access = true
  public_access_prevention    = var.nix_cache_public ? "inherited" : "enforced"
  force_destroy               = true
}

resource "google_storage_bucket_iam_member" "nix_cache_public_read" {
  count  = var.nix_cache_public ? 1 : 0
  bucket = google_storage_bucket.nix_cache.name
  role   = "roles/storage.objectViewer"
  member = "allUsers"
}

# Ultra-least-privilege service account for VMs: ONLY read-only access to the Nix cache bucket.
resource "google_service_account" "nix_cache_reader" {
  account_id   = "orbit-nix-cache-reader"
  display_name = "ORBIT Private Nix Cache Reader (read-only single bucket)"
}

resource "google_storage_bucket_iam_member" "nix_cache_reader" {
  bucket = google_storage_bucket.nix_cache.name
  role   = "roles/storage.objectViewer"
  member = "serviceAccount:${google_service_account.nix_cache_reader.email}"
}

resource "google_compute_network" "orbit_net" {
  name                    = "orbit-global-net"
  auto_create_subnetworks = true
}

# Public internet: HTTPS/HTTP only on Iowa Mission Control (ZERO open UDP ports to 0.0.0.0/0).
resource "google_compute_firewall" "mission_control_public" {
  name    = "orbit-mission-control-public"
  network = google_compute_network.orbit_net.name

  allow {
    protocol = "tcp"
    ports    = ["80", "443"]
  }

  source_ranges = ["0.0.0.0/0"]
  target_tags   = ["orbit-mission-control"]
}

# Private Global VPC: inter-continent ring circulation & telemetry stay 100% inside Google's SDN.
resource "google_compute_firewall" "internal_vpc_udp" {
  name    = "orbit-internal-vpc-udp"
  network = google_compute_network.orbit_net.name

  allow {
    protocol = "udp"
    ports    = ["9000", "9101-9103", "9900"]
  }

  source_ranges = ["10.128.0.0/9"]
  target_tags   = ["orbit-reflector", "orbit-mission-control"]
}

# Operator-only UDP entry (strictly a single /32 CIDR for orbit CLI commands; telemetry :9900 excluded).
resource "google_compute_firewall" "operator_udp" {
  count   = var.operator_cidr != "" ? 1 : 0
  name    = "orbit-operator-udp"
  network = google_compute_network.orbit_net.name

  allow {
    protocol = "udp"
    ports    = ["9000", "9101-9103"]
  }

  source_ranges = [var.operator_cidr]
  target_tags   = ["orbit-reflector", "orbit-mission-control"]
}

resource "google_compute_firewall" "optional_ssh" {
  count   = var.allow_ssh ? 1 : 0
  name    = "orbit-break-glass-ssh"
  network = google_compute_network.orbit_net.name

  allow {
    protocol = "tcp"
    ports    = ["22"]
  }

  source_ranges = ["0.0.0.0/0"]
  target_tags   = ["orbit-reflector", "orbit-mission-control"]
}

# Custom Declarative NixOS GCE Images (built from flake.nix, staged in PRIVATE bucket)
resource "google_compute_image" "nixos_iowa" {
  name   = "orbit-nixos-iowa-${var.image_version}"
  family = "orbit-nixos-iowa"

  raw_disk {
    source = "https://storage.googleapis.com/${google_storage_bucket.gce_images.name}/images/gce-iowa-${var.image_version}.raw.tar.gz"
  }

  lifecycle {
    create_before_destroy = true
    ignore_changes        = [raw_disk]
  }
}

resource "google_compute_image" "nixos_reflector" {
  for_each = local.reflectors
  name     = "orbit-nixos-${each.key}-${var.image_version}"
  family   = "orbit-nixos-${each.key}"

  raw_disk {
    source = "https://storage.googleapis.com/${google_storage_bucket.gce_images.name}/images/gce-${each.key}-${var.image_version}.raw.tar.gz"
  }

  lifecycle {
    create_before_destroy = true
    ignore_changes        = [raw_disk]
  }
}

# Dedicated 10 GB persistent disk strictly for Caddy TLS certs (/var/lib/caddy).
# Holds ZERO AoC/Ring/HTML state; prevents Let's Encrypt rate-limit churn across any future rebuilds.
resource "google_compute_disk" "caddy_certs" {
  name = "orbit-caddy-certs"
  type = "pd-standard"
  zone = "us-central1-a"
  size = 10
}

resource "google_compute_address" "mission_control_ip" {
  name         = "orbit-mission-control-ip"
  region       = "us-central1"
  network_tier = "PREMIUM"
}

resource "google_compute_instance" "mission_control" {
  name                      = "orbit-mission-control"
  machine_type              = var.mission_control_machine_type
  zone                      = "us-central1-a"
  tags                      = ["orbit-mission-control"]
  allow_stopping_for_update = true

  service_account {
    email  = google_service_account.nix_cache_reader.email
    scopes = ["https://www.googleapis.com/auth/devstorage.read_only"]
  }

  boot_disk {
    initialize_params {
      image = google_compute_image.nixos_iowa.self_link
      size  = 20
    }
  }

  attached_disk {
    source      = google_compute_disk.caddy_certs.self_link
    device_name = "orbit-caddy-certs"
  }

  network_interface {
    network    = google_compute_network.orbit_net.id
    network_ip = local.iowa_internal_ip
    access_config {
      nat_ip       = google_compute_address.mission_control_ip.address
      network_tier = "PREMIUM"
    }
  }

  # Secret only — read into tmpfs /run/orbit/secret.env (chmod 600) by systemd; ZERO bash provisioning!
  metadata = {
    orbit-secret = var.orbit_secret
  }
}

resource "google_compute_address" "reflector_ip" {
  for_each     = local.reflectors
  name         = "orbit-${each.key}-ip"
  region       = each.value.region
  network_tier = "PREMIUM"
}

resource "google_compute_instance" "reflector" {
  for_each                  = local.reflectors
  name                      = "orbit-${each.key}"
  machine_type              = var.reflector_machine_type
  zone                      = each.value.zone
  tags                      = ["orbit-reflector"]
  allow_stopping_for_update = true

  service_account {
    email  = google_service_account.nix_cache_reader.email
    scopes = ["https://www.googleapis.com/auth/devstorage.read_only"]
  }

  boot_disk {
    initialize_params {
      image = google_compute_image.nixos_reflector[each.key].self_link
      size  = 10
    }
  }

  network_interface {
    network    = google_compute_network.orbit_net.id
    network_ip = each.value.internal_ip
    access_config {
      nat_ip       = google_compute_address.reflector_ip[each.key].address
      network_tier = "PREMIUM"
    }
  }

  metadata = {
    orbit-secret = var.orbit_secret
  }
}

output "nix_cache_bucket" {
  value = google_storage_bucket.nix_cache.name
}

output "mission_control_ip" {
  value = google_compute_address.mission_control_ip.address
}

output "mission_control_url" {
  value = var.domain != "" ? "https://${var.domain}" : "http://${google_compute_address.mission_control_ip.address}"
}

output "alu_home_endpoint" {
  description = "Set as ORBIT_HOME in your local .orbit.env (Iowa static internal VPC IP)"
  value       = "${local.iowa_internal_ip}:9000"
}

output "alu_entry_endpoint" {
  description = "Set as ORBIT_ENTRY in your local .orbit.env (firewalled external entry to Iowa ALU)"
  value       = "${google_compute_address.mission_control_ip.address}:9000"
}

output "frankfurt_via_endpoint" {
  description = "Set as ORBIT_VIA in your local .orbit.env (firewalled external entry to Frankfurt reflector)"
  value       = "${google_compute_address.reflector_ip["frankfurt"].address}:9101"
}

output "telemetry_endpoint" {
  description = "Internal VPC telemetry endpoint (not exposed publicly)"
  value       = "${local.iowa_internal_ip}:9900"
}

output "reflector_hops" {
  description = "Set as ORBIT_HOPS in your local .orbit.env (static private Global VPC IPs)"
  value = join(",", [
    "1@${local.reflectors["frankfurt"].internal_ip}:9101",
    "2@${local.reflectors["tokyo"].internal_ip}:9102",
    "3@${local.reflectors["sydney"].internal_ip}:9103",
  ])
}
