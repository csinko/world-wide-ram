#![cfg_attr(not(feature = "std"), no_std)]

pub mod crypto;
pub mod packet;
pub mod rs;

pub use crypto::{hmac_sha256, sha256, verify_hmac_sha256};
pub use packet::{
    ControlAction, ControlPayload, HeartbeatPayload, MemoryTier, OrbitPacket, OtaWavePayload,
    PacketKind, RegFile, RouteHop, HEADER_SIZE, MAX_HOPS, MAX_PAYLOAD, RING_HEARTBEAT,
    RING_WORKSPACE_BASE,
};
pub use rs::{encode_stripe, reconstruct_stripe, RsError, MAX_SHARDS};
