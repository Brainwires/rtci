variable "name" {
  description = "Resource name prefix for the rtci-turn edge fleet"
  type        = string
  default     = "rtci-turn-edge"
}

variable "vpc_id" {
  description = "VPC ID where the rtci-turn security group is created"
  type        = string
}

variable "subnet_ids" {
  description = "Public subnet IDs with public IPv4/IPv6 egress for TURN edge nodes"
  type        = list(string)
}

variable "ami_id" {
  description = "Ubuntu 24.04 / Debian 12+ Linux AMI ID (x86_64 or arm64)"
  type        = string
}

variable "instance_type" {
  description = "Instance type for TURN edge nodes (network-optimized recommended, e.g. c7gn.large or c7i.large)"
  type        = string
  default     = "c7gn.large"
}

variable "ssh_key_name" {
  description = "Optional EC2 SSH key pair name"
  type        = string
  default     = ""
}

variable "iam_instance_profile_name" {
  description = "Optional IAM instance profile name (e.g. for reading static auth secret from SSM Parameter Store)"
  type        = string
  default     = ""
}

variable "desired_capacity" {
  description = "Desired number of TURN edge instances"
  type        = number
  default     = 2
}

variable "min_size" {
  description = "Minimum number of TURN edge instances"
  type        = number
  default     = 2
}

variable "max_size" {
  description = "Maximum number of TURN edge instances"
  type        = number
  default     = 10
}

variable "rtci_turn_version" {
  description = "rtci-turn GitHub release version tag (e.g. v1.4.0)"
  type        = string
  default     = "v1.4.0"
}

variable "turn_realm" {
  description = "TURN authentication realm (e.g. turn.example.org)"
  type        = string
}

variable "turn_port" {
  description = "STUN/TURN UDP and TCP listening port"
  type        = number
  default     = 3478
}

variable "turns_port" {
  description = "TURNS TLS listening port"
  type        = number
  default     = 5349
}

variable "turns_alt_port" {
  description = "Optional alternate TURNS TLS port (e.g. 443; set 0 to disable)"
  type        = number
  default     = 443
}

variable "min_relay_port" {
  description = "Lower bound of UDP and RFC 6062 TCP relay port range"
  type        = number
  default     = 49152
}

variable "max_relay_port" {
  description = "Upper bound of UDP and RFC 6062 TCP relay port range"
  type        = number
  default     = 65535
}

variable "metrics_addr" {
  description = "Loopback HTTP bind address for Prometheus /metrics and /admin/drain"
  type        = string
  default     = "127.0.0.1:9100"
}

variable "drain_timeout_seconds" {
  description = "Seconds to drain active TURN allocations on SIGTERM or reboot guard"
  type        = number
  default     = 2700
}

variable "cert_reload_interval" {
  description = "Seconds between TLS PEM mtime hot-reload checks"
  type        = number
  default     = 300
}

variable "user_quota" {
  description = "Maximum concurrent allocations per user (0 = unlimited)"
  type        = number
  default     = 64
}

variable "total_quota" {
  description = "Maximum total concurrent allocations per node (0 = unlimited)"
  type        = number
  default     = 4096
}

variable "max_bps" {
  description = "Per-allocation bandwidth cap in bytes/sec (0 = unlimited)"
  type        = number
  default     = 0
}

variable "enable_ebpf" {
  description = "Enable Linux XDP/TC ChannelData kernel offload (--offload auto)"
  type        = bool
  default     = false
}

variable "ebpf_iface" {
  description = "Network interface for Linux eBPF XDP/TC offload"
  type        = string
  default     = "ens5"
}

variable "static_auth_secret_ssm_arn" {
  description = "Optional AWS SSM Parameter name/ARN containing the coturn-compatible HMAC secret"
  type        = string
  default     = ""
}

variable "tls_cert_path" {
  description = "Optional path to fullchain PEM certificate on the node"
  type        = string
  default     = ""
}

variable "tls_key_path" {
  description = "Optional path to private key PEM file on the node"
  type        = string
  default     = ""
}

variable "alternate_server" {
  description = "Optional IP:PORT returned via RFC 5389 300 Try Alternate while draining"
  type        = string
  default     = ""
}

variable "allowed_client_cidrs" {
  description = "IPv4 CIDRs allowed to reach STUN/TURN/relay ports"
  type        = list(string)
  default     = ["0.0.0.0/0"]
}

variable "allowed_client_ipv6_cidrs" {
  description = "IPv6 CIDRs allowed to reach STUN/TURN/relay ports"
  type        = list(string)
  default     = ["::/0"]
}

variable "tags" {
  description = "Additional tags applied to all created resources"
  type        = map(string)
  default     = {}
}
