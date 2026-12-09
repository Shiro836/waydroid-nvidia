pub mod optical_flow;
pub mod stats;
pub mod vk_ctx;
pub mod vk_ffi;
pub mod wl_client;
pub mod wl_server;

pub const TEST_PATTERN_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/test_pattern.spv"));
pub const SGSR1_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sgsr1.spv"));
pub const OF_INTERP_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/of_interp.spv"));
pub const OVERLAY_BLEND_SPV: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_blend.spv"));
