//! Session 0 dual-process host architecture contracts:
//! lock-free shared-memory encoded-frame ring buffer and control-plane IPC messages.
// Phase 1 establishes the tested contracts before Phase 3/4 wire the live agent endpoints.
#[allow(dead_code)]
pub(crate) mod protocol;
#[allow(dead_code)]
pub(crate) mod ring_buffer;
