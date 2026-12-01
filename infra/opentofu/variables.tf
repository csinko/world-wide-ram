variable "project_id" {
  type        = string
  description = "GCP Project ID (with Compute Engine API enabled)"
}

variable "orbit_secret" {
  type        = string
  sensitive   = true
  description = "Shared 32-byte HMAC-SHA256 secret for Golden Wave OTA & signed route splicing"
}

variable "release_base_url" {
  type        = string
  description = "Base URL hosting the prebuilt x86_64-linux orbit-reflector binary (e.g. GitHub Release)"
}

variable "repo_raw_base" {
  type        = string
  description = "Raw GitHub URL to mission-control directory (e.g. https://raw.githubusercontent.com/csinko/world-wide-ram/master/mission-control)"
}

variable "domain" {
  type        = string
  default     = ""
  description = "Public domain for Mission Control automatic HTTPS via Caddy (leave blank for HTTP on IP)"
}

variable "reflector_machine_type" {
  type    = string
  default = "e2-micro"
}

variable "mission_control_machine_type" {
  type    = string
  default = "e2-small"
}

variable "max_viewers" {
  type    = number
  default = 20000
}

variable "allow_ssh" {
  type        = bool
  default     = false
  description = "Keep false post-Day 0 for 100% zero-SSH planetary operations"
}

variable "operator_cidr" {
  type        = string
  default     = ""
  description = "Single operator IPv4 CIDR (e.g. 1.2.3.4/32) allowed to send UDP orbit CLI commands; leave blank to block all external UDP"
}

variable "mission_control_internal_ip" {
  type        = string
  default     = ""
  description = "Optional static internal VPC IP for Iowa (e.g. 10.128.0.5) so zero-downtime Iowa replacements keep the same internal IP"
}
