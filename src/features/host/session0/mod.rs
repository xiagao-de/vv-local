//! Session 0 dual-process host architecture contracts:
//! lock-free shared-memory encoded-frame ring buffer, control-plane IPC messages,
//! and cross-session user-context SID isolation.
// Phase 1/2 establish the tested contracts before Phase 3/4 wire the live agent endpoints.
#[allow(dead_code)]
pub(crate) mod ipc_audio;
#[allow(dead_code)]
pub(crate) mod ipc_video;
#[allow(dead_code)]
pub(crate) mod protocol;
#[allow(dead_code)]
pub(crate) mod ring_buffer;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod supervisor;
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) mod user_isolation;
