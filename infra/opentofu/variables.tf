variable "project_id" {
  type        = string
  description = "GCP Project ID (with Compute Engine and Cloud Storage APIs enabled)"
}

variable "orbit_secret" {
  type        = string
  sensitive   = true
  description = "Shared 32-byte HMAC-SHA256 secret for Golden Wave OTA & signed route splicing"
}

variable "image_version" {
  type        = string
  default     = "v1"
  description = "NixOS GCE image version tag uploaded to gs://<project_id>-nix-cache/images/"
}

variable "domain" {
  type        = string
  default     = "worldwideram.com"
  description = "Public domain for Mission Control automatic HTTPS via Caddy"
}

variable "reflector_machine_type" {
  type    = string
  default = "e2-micro"
}

variable "mission_control_machine_type" {
  type    = string
  default = "e2-small"
}

variable "allow_ssh" {
  type        = bool
  default     = false
  description = "Keep false for 100% zero-SSH planetary operations"
}

variable "operator_cidr" {
  type        = string
  default     = ""
  description = "Single operator IPv4 CIDR (e.g. 1.2.3.4/32) allowed to send UDP orbit CLI commands; leave blank to block all external UDP"
}
