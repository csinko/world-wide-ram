# OpenTofu / Terraform IaC for ORBIT's 3 Global Stateless Reflector Nodes
# (Bare VPSes via Hetzner Cloud — zero Kubernetes overhead on the UDP fiber path!)
#
# Usage:
#   cd infra/opentofu
#   tofu init
#   tofu apply -var="hcloud_token=..." -var="orbit_secret=..." -var="telemetry_endpoint=1.2.3.4:9900"

terraform {
  required_version = ">= 1.6.0"
  required_providers {
    hcloud = {
      source  = "hetznercloud/hcloud"
      version = "~> 1.48"
    }
  }
}

provider "hcloud" {
  token = var.hcloud_token
}

locals {
  reflectors = {
    frankfurt = { location = "fsn1", region_id = 1, port = 9101 }
    helsinki  = { location = "hel1", region_id = 2, port = 9102 }
    singapore = { location = "sin",  region_id = 3, port = 9103 }
  }
}

resource "hcloud_firewall" "orbit_udp_only" {
  name = "orbit-reflector-udp-only"

  # Only allow the reflector UDP ports (SSH optional on Day 0, can be toggled off via var.allow_ssh!)
  rule {
    direction  = "in"
    protocol   = "udp"
    port       = "9101-9103"
    source_ips = ["0.0.0.0/0", "::/0"]
  }

  dynamic "rule" {
    for_each = var.allow_ssh ? [1] : []
    content {
      direction  = "in"
      protocol   = "tcp"
      port       = "22"
      source_ips = ["0.0.0.0/0", "::/0"]
    }
  }
}

resource "hcloud_server" "reflector" {
  for_each     = local.reflectors
  name         = "orbit-${each.key}"
  server_type  = var.server_type
  image        = "ubuntu-24.04"
  location     = each.value.location
  ssh_keys     = var.ssh_key_names
  firewall_ids = [hcloud_firewall.orbit_udp_only.id]

  user_data = templatefile("${path.module}/cloud-init.yaml.tftpl", {
    region             = each.key
    region_id          = each.value.region_id
    port               = each.value.port
    orbit_secret       = var.orbit_secret
    telemetry_endpoint = var.telemetry_endpoint
    reflector_url      = var.reflector_release_url
  })
}

output "reflector_hops" {
  description = "Ready-to-use ORBIT_HOPS value for .orbit.env"
  value = join(",", [
    for k, s in hcloud_server.reflector :
    "${local.reflectors[k].region_id}@${s.ipv4_address}:${local.reflectors[k].port}"
  ])
}
