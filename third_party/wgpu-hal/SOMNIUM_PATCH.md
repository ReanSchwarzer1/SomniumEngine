# wgpu-hal 30.0.1 with one fix

A copy of wgpu-hal 30.0.1 from crates.io (MIT or Apache-2.0), used through `[patch.crates-io]`. Its examples and
test-only dependencies are left out. Every change is in `src/vulkan/device.rs`, marked SOMNIUM PATCH:

1. The memory budget check (`MemoryBudgetThresholds::for_resource_creation`) no longer calls an upload out of memory
   because the small CPU-writable heap of a card without Resizable BAR is full, while system memory, which
   gpu-allocator goes on to, has room.
2. `SOMNIUM_UPLOAD_HEAP_MIB=<n>` makes the check see such a heap on any card, to test it.

When wgpu is updated: see whether upstream has fixed `error_if_would_oom_on_resource_allocation`. If it has, delete this
folder and the `[patch.crates-io]` lines; if not, carry the two changes over. The tests at the end of the file say why.
