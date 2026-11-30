variable "hcloud_token" {
  type      = string
  sensitive = true
}

variable "orbit_secret" {
  type        = string
  sensitive   = true
  description = "Shared HMAC-SHA256 secret for Golden Wave OTA & signed route splicing"
}

variable "telemetry_endpoint" {
  type        = string
  description = "Public IP:port of Mission Control passive UDP tap (e.g. 203.0.113.10:9900)"
}

variable "reflector_release_url" {
  type        = string
  description = "URL to prebuilt x86_64-linux orbit-reflector binary from GitHub Releases"
}

variable "server_type" {
  type    = string
  default = "cpx11"
}

variable "ssh_key_names" {
  type    = list(string)
  default = []
}

variable "allow_ssh" {
  type        = bool
  default     = false
  description = "Keep false after Day 0 for 100% zero-SSH planetary operations!"
}
