# OpenTofu / Terraform IaC for ORBIT on Google Cloud Platform (GCP Premium Tier)
#
# Provisions:
#   - 1 Global VPC spanning 4 continents over Google's private subsea fiber network
#   - 3 Stateless UDP Reflectors: Frankfurt (europe-west3), Tokyo (asia-northeast1), Sydney (australia-southeast1)
#   - 1 High-Scale Public Mission Control node (us-central1) with Caddy automatic HTTPS
#
# Usage:
#   gcloud auth application-default login
#   cd infra/opentofu && tofu init
#   tofu apply \
#     -var="project_id=your-gcp-project" \
#     -var="orbit_secret=$(openssl rand -hex 32)" \
#     -var="release_base_url=https://github.com/<you>/orbit/releases/download/v0.1.0" \
#     -var="domain=worldwideram.com"

terraform {
  required_version = ">= 1.6.0"
  required_providers {
    google = {
      source  = "hashicorp/google"
      version = "~> 6.0"
    }
  }
}

provider "google" {
  project = var.project_id
  region  = "us-central1"
}

locals {
  reflectors = {
    frankfurt = { region = "europe-west3", zone = "europe-west3-a", region_id = 1, port = 9101 }
    tokyo     = { region = "asia-northeast1", zone = "asia-northeast1-a", region_id = 2, port = 9102 }
    sydney    = { region = "australia-southeast1", zone = "australia-southeast1-a", region_id = 3, port = 9103 }
  }
}

resource "google_compute_network" "orbit_net" {
  name                    = "orbit-global-net"
  auto_create_subnetworks = true
}

resource "google_compute_firewall" "reflector_udp" {
  name    = "orbit-reflector-udp-only"
  network = google_compute_network.orbit_net.name

  allow {
    protocol = "udp"
    ports    = ["9101-9103"]
  }

  source_ranges = ["0.0.0.0/0"]
  target_tags   = ["orbit-reflector"]
}

resource "google_compute_firewall" "mission_control_public" {
  name    = "orbit-mission-control-public"
  network = google_compute_network.orbit_net.name

  allow {
    protocol = "tcp"
    ports    = ["80", "443"]
  }
  allow {
    protocol = "udp"
    ports    = ["9000", "9900"]
  }

  source_ranges = ["0.0.0.0/0"]
  target_tags   = ["orbit-mission-control"]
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

resource "google_compute_address" "mission_control_ip" {
  name         = "orbit-mission-control-ip"
  region       = "us-central1"
  network_tier = "PREMIUM"
}

resource "google_compute_instance" "mission_control" {
  name         = "orbit-mission-control"
  machine_type = var.mission_control_machine_type
  zone         = "us-central1-a"
  tags         = ["orbit-mission-control"]

  boot_disk {
    initialize_params {
      image = "debian-cloud/debian-12"
      size  = 20
    }
  }

  network_interface {
    network = google_compute_network.orbit_net.id
    access_config {
      nat_ip       = google_compute_address.mission_control_ip.address
      network_tier = "PREMIUM"
    }
  }

  metadata_startup_script = templatefile("${path.module}/mission-control-startup.sh.tftpl", {
    domain           = var.domain
    repo_raw_base    = var.repo_raw_base
    release_base_url = var.release_base_url
    orbit_secret     = var.orbit_secret
    max_clients      = var.max_viewers
  })
}

resource "google_compute_address" "reflector_ip" {
  for_each     = local.reflectors
  name         = "orbit-${each.key}-ip"
  region       = each.value.region
  network_tier = "PREMIUM"
}

resource "google_compute_instance" "reflector" {
  for_each     = local.reflectors
  name         = "orbit-${each.key}"
  machine_type = var.reflector_machine_type
  zone         = each.value.zone
  tags         = ["orbit-reflector"]

  boot_disk {
    initialize_params {
      image = "debian-cloud/debian-12"
      size  = 10
    }
  }

  network_interface {
    network = google_compute_network.orbit_net.id
    access_config {
      nat_ip       = google_compute_address.reflector_ip[each.key].address
      network_tier = "PREMIUM"
    }
  }

  metadata_startup_script = templatefile("${path.module}/reflector-startup.sh.tftpl", {
    region             = each.key
    region_id          = each.value.region_id
    port               = each.value.port
    orbit_secret       = var.orbit_secret
    telemetry_endpoint = "${google_compute_address.mission_control_ip.address}:9900"
    reflector_url      = "${var.release_base_url}/orbit-reflector"
  })
}

output "mission_control_ip" {
  description = "Point your domain's A record here (e.g. Cloudflare orange-cloud proxied)"
  value       = google_compute_address.mission_control_ip.address
}

output "mission_control_url" {
  value = var.domain != "" ? "https://${var.domain}" : "http://${google_compute_address.mission_control_ip.address}"
}

output "alu_home_endpoint" {
  description = "Set as ORBIT_HOME in your local .orbit.env (us-central1 stateless ALU)"
  value       = "${google_compute_address.mission_control_ip.address}:9000"
}

output "telemetry_endpoint" {
  description = "Set as ORBIT_TELEMETRY in your local .orbit.env"
  value       = "${google_compute_address.mission_control_ip.address}:9900"
}

output "reflector_hops" {
  description = "Set as ORBIT_HOPS in your local .orbit.env"
  value = join(",", [
    "1@${google_compute_address.reflector_ip["frankfurt"].address}:9101",
    "2@${google_compute_address.reflector_ip["tokyo"].address}:9102",
    "3@${google_compute_address.reflector_ip["sydney"].address}:9103",
  ])
}
