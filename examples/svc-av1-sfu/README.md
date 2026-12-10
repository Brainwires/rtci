# AV1 SVC + SFU Dependency Descriptor Example

Demonstrates composing `rtci-video` (`SvcRateAllocator`, `DependencyDescriptorWriter`) with
`rtci-sfu` (`SvcLayerRouter`, `DdRewriter`) to route L2T2 AV1 SVC streams across bandwidth
drops and recoveries while keeping outgoing AOM Dependency Descriptor `frame_number`s strictly
contiguous.

## Run

```sh
cargo run -p rtci-svc-av1-sfu-example
```
