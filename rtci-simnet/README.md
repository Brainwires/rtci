# rtci-simnet

Deterministic, virtual-time network simulator for testing real WebRTC calls under realistic
impairments without real sockets, wall clocks, or timing flakiness.

## Features

- **Core (default, pure Rust, `#![forbid(unsafe_code)]`, zero async runtime deps):**
  - `LinkProfile`, `LinkStats`, `Wire`, `Sent`, `SentFate`, `Dropper`
  - **NAT models** (`nat::NatTable`, `NatType::{None, EndpointIndependent, AddressDependent, Symmetric}` with binding expiry and hairpinning)
  - **Firewalls** (`FirewallRule::{AllowAll, BlockUdp, AllowOutboundOnly}`)
  - **Gilbert-Elliott burst loss** (`aqm::BurstLoss`)
  - **L4S ECN-CE Active Queue Management** (`aqm::AqmConfig`, `aqm::AqmQueue` marking ECT(1) datagrams with `EcnCodepoint::Ce` when queue delay crosses threshold)
  - **Time-varying bandwidth schedules** (`LinkProfile::rate_schedule`)
- **`mock-runtime` feature (opt-in):**
  - `run`, `run_seeded`, `SimNet`, and `SimHost` implementing `rtci_stream_driver::runtime::Runtime` over `MockRuntime` with mid-call interface roaming (`SimHost::set_addresses`) and reproducible wire traces (`SimNet::trace`).

## Licence

MIT or Apache-2.0.
