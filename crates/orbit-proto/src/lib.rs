//! Wire protocol, erasure coding, and message authentication for ORBIT.
//!
//! This crate has zero external dependencies and builds under `no_std`,
//! keeping the packet format, Reed-Solomon codec, and HMAC primitives
//! small enough to audit by hand.

#![cfg_attr(not(feature = "std"), no_std)]

pub mod crypto;
pub mod packet;
pub mod rs;
pub mod web;

pub use crypto::{hmac_sha256, sha256, verify_hmac_sha256};
pub use packet::{
    ControlAction, ControlPayload, HeartbeatPayload, MemoryTier, OrbitPacket, OtaWavePayload,
    PacketKind, RegFile, RouteHop, DEFAULT_DATA_SHARDS, DEFAULT_PARITY_SHARDS, DEFAULT_SHARD_LEN,
    DEFAULT_STRIPE_LEN, DEFAULT_TOTAL_SHARDS, HEADER_SIZE, MAX_HOPS, MAX_PAYLOAD, RING_GUESTBOOK,
    RING_HEARTBEAT, RING_WEB_CONTENT, RING_WORKSPACE_BASE,
};
pub use rs::{encode_stripe, reconstruct_stripe, RsError, MAX_SHARDS};
pub use web::{
    GuestbookEntry, GuestbookStripe, WebAssetChunk, ASSET_INDEX_HTML, ASSET_MAN, ASSET_RFC,
    GUESTBOOK_MAX_ENTRIES, GUESTBOOK_MSG_MAX, GUESTBOOK_NAME_MAX, WEB_CHUNK_MAX_DATA,
};
