# rtci-simnet

Deterministic, virtual-time network simulator for testing real WebRTC calls under realistic
impairments without real sockets, wall clocks, or timing flakiness.

## Features

- **Core (default, pure Rust, `#![forbid(unsafe_code)]`, zero async runtime deps):**
  - `LinkProfile`, `ChaosConfig`, `LinkStats`, `Wire`, `Sent`, `SentFate`, `PacketTrace`, `Dropper`
  - **NAT models** (`nat::NatTable`, `nat::NatStats`, `NatType::{None, EndpointIndependent, AddressDependent, Symmetric}` with deterministic seeded port allocation, binding expiry, and hairpinning)
  - **Firewalls** (`FirewallRule::{AllowAll, BlockUdp, AllowOutboundOnly}`)
  - **Gilbert-Elliott burst loss** (`aqm::BurstLoss`)
  - **L4S ECN-CE Active Queue Management** (`aqm::AqmConfig`, `aqm::AqmQueue`, `aqm::AqmStats` marking ECT(1) datagrams with `EcnCodepoint::Ce` when queue delay crosses threshold)
  - **Time-varying bandwidth schedules** (`LinkProfile::rate_schedule`) evaluated dynamically as virtual time advances
  - **Chaos & clock impairments** (`ChaosConfig`: per-host signed clock offset & ppm drift, packet duplication, deterministic bit corruption, payload truncation, and path MTU blackholing)
- **`mock-runtime` feature (opt-in):**
  - `run`, `run_seeded`, `SimNet`, and `SimHost` implementing `rtci_stream_driver::runtime::Runtime` over `MockRuntime` with live NAT translation/hairpinning, L4S ECN-CE propagation, dynamic bandwidth schedules, chaos injection, mid-call interface roaming (`SimHost::set_addresses`), and reproducible wire traces (`SimNet::trace`, `SimNet::packet_trace`).

## Licence

MIT or Apache-2.0.
