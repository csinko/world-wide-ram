//! Wire protocol, erasure coding, and message authentication for ORBIT.
//!
//! This crate has zero external dependencies and builds under `no_std`,
//! keeping the packet format, Reed-Solomon codec, and HMAC primitives
//! small enough to audit by hand.

#![cfg_attr(not(feature = "std"), no_std)]

pub mod crypto;
#[cfg(feature = "std")]
pub mod ota;
pub mod packet;
pub mod rs;
#[cfg(feature = "std")]
pub mod trace;
pub mod web;

pub use crypto::{hmac_sha256, sha256, verify_hmac_sha256};
#[cfg(feature = "std")]
pub use ota::{
    parse_hex_sha256, parse_nix_store_path, OtaStager, DEFAULT_NIX_CACHE_URL, DEFAULT_OTA_BASE_URL,
};
pub use packet::{
    ControlAction, ControlPayload, HeartbeatPayload, MemoryTier, OrbitPacket, OtaWavePayload,
    PacketKind, RegFile, RouteHop, CHAMBER_BIT, DEFAULT_DATA_SHARDS, DEFAULT_PARITY_SHARDS,
    DEFAULT_SHARD_LEN, DEFAULT_STRIPE_LEN, DEFAULT_TOTAL_SHARDS, HEADER_SIZE, MAX_HOPS,
    MAX_PAYLOAD, MAX_RS_DATA_SHARDS, MAX_RS_PARITY_SHARDS, MAX_RS_SHARD_LEN, OTA_FLAG_EXEC_ALU,
    OTA_FLAG_EXEC_REFLECTOR, OTA_FLAG_EXEC_SERVER, OTA_FLAG_NIX_SWITCH, PKT_FLAG_ECHO,
    PKT_PARK_MAX, RING_GUESTBOOK, RING_HEARTBEAT, RING_WEB_CONTENT, RING_WORKSPACE_BASE,
};
pub use rs::{encode_stripe, reconstruct_stripe, RsError, MAX_SHARDS};
pub use web::{
    GuestbookEntry, GuestbookStripe, WebAssetChunk, ASSET_INDEX_HTML, ASSET_MAN, ASSET_PLAY_HTML,
    ASSET_RFC, GUESTBOOK_MAX_ENTRIES, GUESTBOOK_MSG_MAX, GUESTBOOK_NAME_MAX, WEB_CHUNK_MAX_DATA,
    WEB_ENC_BROTLI, WEB_ENC_GZIP, WEB_ENC_RAW,
};
