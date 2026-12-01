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
  description = "NixOS GCE image version tag uploaded to private gs://<project_id>-gce-images/images/"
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

variable "billing_account_id" {
  type        = string
  default     = ""
  description = "GCP Billing Account ID (e.g. 012345-6789AB-CDEF01) for budget alerts & runaway kill-switch"
}

variable "nix_cache_public" {
  type        = bool
  default     = false
  description = "Keep false: Nix binary cache is strictly private (read via least-privilege GCE service account)"
}

variable "alert_email" {
  type        = string
  default     = ""
  description = "Email address for Cloud Monitoring egress/uptime alerts and Cloud Billing budget warnings"
}

variable "headsup_budget_usd" {
  type        = number
  default     = 100
  description = "Monthly USD threshold for early heads-up billing warnings (50%, 80%, 100%)"
}

variable "killswitch_budget_usd" {
  type        = number
  default     = 1000
  description = "Monthly actual USD spend that trips the emergency kill-switch (stops all VMs + locks down public GCS)"
}
