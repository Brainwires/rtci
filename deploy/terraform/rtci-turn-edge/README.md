# `rtci-turn-edge` Terraform / OpenTofu Module

Provisions hardened bare-metal-style Linux edge nodes running [`rtci-turn`](../../rtci-turn/README.md)
with:

- **Firewall rules**: `3478/udp`, `3478/tcp`, `5349/tcp`, optional `443/tcp`, and `49152-65535/udp+tcp`.
- **`nf_conntrack` `NOTRACK` bypass (`nftables`)**: prevents kernel conntrack table exhaustion
  under high-PPS UDP media relay load.
- **Socket buffer sysctl tuning**: 32 MiB `rmem_max` / `wmem_max`, 64k `netdev_max_backlog`, and
  ephemeral port separation (`10000-48999`) so host outbound sockets never collide with the
  `49152-65535` relay pool.
- **Hardened systemd unit**: `CAP_NET_BIND_SERVICE`, `LimitNOFILE=1048576`, `TimeoutStopSec=3600`,
  `ExecReload=/bin/kill -HUP $MAINPID` (zero-downtime TLS cert reload), and `--drain-timeout 2700`.
- **Auto-drain reboot guard** (`/usr/local/sbin/rtci-turn-drain-reboot.sh`): triggers
  `POST /admin/drain`, polls `rtci_turn_active_allocations == 0`, stops the service cleanly, and
  reboots only after active calls finish.

## Usage

```hcl
module "rtci_turn_edge" {
  source = "./deploy/terraform/rtci-turn-edge"

  name          = "prod-turn-us-east"
  vpc_id        = "vpc-0123456789abcdef0"
  subnet_ids    = ["subnet-0aaa", "subnet-0bbb"]
  ami_id        = "ami-0123456789abcdef0"
  instance_type = "c7gn.large"
  turn_realm    = "turn.example.org"

  # Optional: enable Linux XDP/TC ChannelData kernel offload (4.8+ Gbit/s)
  enable_ebpf = true
  ebpf_iface  = "ens5"
}
```
