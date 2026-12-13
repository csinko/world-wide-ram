//! Binary packet format for source-routed planetary delay-line memory.
//!
//! Every ORBIT datagram fits inside a single 1,280-byte IPv6/Ethernet-safe MTU
//! so undersea hops never fragment packets:
//!
//! ```text
//!  0      4   5    6    7      8       10          12        20
//! +------+---+----+----+------+-------+-----------+---------+----------+
//! | ORB0 | v |kind|tier| dir  |ring_id|payload_len|   lap   |stripe_id |
//! +------+---+----+----+------+-------+-----------+---------+----------+
//!  24     25   26   27    28   29    30..32   32             36        44
//! +------+----+----+-----+----+-----+-------+--------------+--------------+
//! |shard | k  | m  |hops |idx |flags| epoch |total_dwell_us| lap_start_ms |
//! +------+----+----+-----+----+-----+-------+--------------+--------------+
//!  44..108                                  108..112    112..112+len
//! +----------------------------------------+-----------+--------------+
//! |         RouteHop itinerary (8 x 8 B)   |   CRC32   |   payload    |
//! +----------------------------------------+-----------+--------------+
//! ```
//!
//! `flags` bit 0 marks an *echo*: a copy of a shard the ALU is holding, sent once round the shortest loop
//! (Home -> next reflector -> Home) so a SIGKILL never strands a stripe. Bits 1..7 are the *park*
//! count: a workspace stripe whose turn has not come yet circles the same short loop without counting a
//! lap, and the count keeps each pass distinct (the ALU stops at 8 and sends full laps from then on).
//! A packet on the short loop has `hop_count = 2` but keeps its full itinerary in `hops`;
//! [`OrbitPacket::full_route_len`] recovers it.
//! `epoch` names the process that emitted the packet (0 = CLI, otherwise the ALU's boot clock); the ALU
//! never mixes shards of two epochs in one Reed-Solomon decode. See RFC-0001 section 1.1.

/// `flags` bit: this shard is an echo (joins or starts a stripe at Home, never forwarded again).
pub const PKT_FLAG_ECHO: u8 = 0x01;
/// Largest park count the flags byte can carry (7 bits).
pub const PKT_PARK_MAX: u8 = 0x7F;

pub const MAGIC: [u8; 4] = *b"ORB0";
pub const MAGIC_COMPACT: [u8; 4] = *b"ORB2";
pub const PROTO_VERSION: u8 = 1;
pub const MAX_HOPS: usize = 8;
pub const MAX_PAYLOAD: usize = 1024;
pub const HEADER_SIZE: usize = 112;
/// Fixed prefix + trailing CRC32 of an `ORB2` compact packet (28 B fixed + 8*route_len + 4 B CRC).
/// For our 4-continent planetary ring, total ORBIT header is 64 bytes (down from 112 B).
pub const COMPACT_FIXED_SIZE: usize = 28;
pub const COMPACT_CRC_SIZE: usize = 4;

/// Ring 0 carries the permanent 25-day heartbeat and solved-star archive.
pub const RING_HEARTBEAT: u16 = 0;
/// Ring 1 carries the active daily puzzle workspace.
pub const RING_WORKSPACE_BASE: u16 = 1;
/// Ring 2 carries gzipped HTTP assets (index.html, RFC-0001.txt, orbit.1) and the hit counter.
pub const RING_WEB_CONTENT: u16 = 2;
/// Ring 3 carries the 16-entry circular 1994 guestbook (zero database, zero disk).
pub const RING_GUESTBOOK: u16 = 3;

/// Standard 4+2 Reed-Solomon stripe geometry and generalized `k+m <= 6` limits.
pub const DEFAULT_SHARD_LEN: usize = 512;
pub const DEFAULT_DATA_SHARDS: usize = 4;
pub const DEFAULT_PARITY_SHARDS: usize = 2;
pub const DEFAULT_TOTAL_SHARDS: usize = DEFAULT_DATA_SHARDS + DEFAULT_PARITY_SHARDS;
pub const DEFAULT_STRIPE_LEN: usize = DEFAULT_SHARD_LEN * DEFAULT_DATA_SHARDS;
/// Upper bounds for generalized 6-shard RS modes (`2+4` Ring 0, `3+3` Ring 1/2/3, `4+2` legacy).
pub const MAX_RS_SHARD_LEN: usize = 700;
pub const MAX_RS_DATA_SHARDS: usize = 4;
pub const MAX_RS_PARITY_SHARDS: usize = 4;
/// Bit 15 of `stripe_id` distinguishes Chamber A (0) from Chamber B (1) on dual-chamber rings.
pub const CHAMBER_BIT: u32 = 1 << 15;

/// L1 in-packet register header budget (rides inline inside every workspace stripe).
pub const REG_CAPACITY_BYTES: usize = 16;
/// Regional L2 bandwidth-delay budget (~25 ms RTT at 20 Mbps after parity).
pub const REGIONAL_CAPACITY_BYTES: usize = 48 * 1024;
/// Transoceanic L3 bandwidth-delay budget (~400 ms RTT at 50 Mbps after parity).
pub const OCEAN_CAPACITY_BYTES: usize = 2 * 1024 * 1024;

/// Physical memory tiers enforced at compile time by `orbit-lang`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MemoryTier {
    Reg = 0,
    Regional = 1,
    Ocean = 2,
}

impl MemoryTier {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Reg),
            1 => Some(Self::Regional),
            2 => Some(Self::Ocean),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Reg => "@reg",
            Self::Regional => "@regional",
            Self::Ocean => "@ocean",
        }
    }

    pub fn max_bytes(self) -> usize {
        match self {
            Self::Reg => REG_CAPACITY_BYTES,
            Self::Regional => REGIONAL_CAPACITY_BYTES,
            Self::Ocean => OCEAN_CAPACITY_BYTES,
        }
    }
}

/// Discriminator for ORBIT datagram payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PacketKind {
    Heartbeat = 0,
    DataShard = 1,
    ParityShard = 2,
    ProgramInject = 3,
    OtaWave = 4,
    Control = 5,
}

impl PacketKind {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Heartbeat),
            1 => Some(Self::DataShard),
            2 => Some(Self::ParityShard),
            3 => Some(Self::ProgramInject),
            4 => Some(Self::OtaWave),
            5 => Some(Self::Control),
            _ => None,
        }
    }
}

/// One stop along a packet's source-routed planetary itinerary (8 bytes on wire).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RouteHop {
    pub ipv4: [u8; 4],
    pub port: u16,
    pub region_id: u8,
    pub ota_version: u8,
}

impl RouteHop {
    pub const fn new(ipv4: [u8; 4], port: u16, region_id: u8) -> Self {
        Self {
            ipv4,
            port,
            region_id,
            ota_version: 1,
        }
    }

    pub fn encode(&self, out: &mut [u8; 8]) {
        out[0..4].copy_from_slice(&self.ipv4);
        out[4..6].copy_from_slice(&self.port.to_be_bytes());
        out[6] = self.region_id;
        out[7] = self.ota_version;
    }

    pub fn decode(inp: &[u8; 8]) -> Self {
        Self {
            ipv4: [inp[0], inp[1], inp[2], inp[3]],
            port: u16::from_be_bytes([inp[4], inp[5]]),
            region_id: inp[6],
            ota_version: inp[7],
        }
    }
}

/// Fixed 16-byte L1 register file (`@reg`) carried inside orbital packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RegFile {
    pub phase: u8,
    pub round: u8,
    pub flags: u16,
    pub r0: u32,
    pub accum: i64,
}

impl RegFile {
    pub fn to_bytes(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0] = self.phase;
        out[1] = self.round;
        out[2..4].copy_from_slice(&self.flags.to_be_bytes());
        out[4..8].copy_from_slice(&self.r0.to_be_bytes());
        out[8..16].copy_from_slice(&self.accum.to_be_bytes());
        out
    }

    pub fn from_bytes(inp: &[u8; 16]) -> Self {
        Self {
            phase: inp[0],
            round: inp[1],
            flags: u16::from_be_bytes([inp[2], inp[3]]),
            r0: u32::from_be_bytes([inp[4], inp[5], inp[6], inp[7]]),
            accum: i64::from_be_bytes([
                inp[8], inp[9], inp[10], inp[11], inp[12], inp[13], inp[14], inp[15],
            ]),
        }
    }
}

/// Persistent Ring 0 payload carrying uptime, counters, and all 25 AoC answers.
///
/// This structure is never written to disk; it exists only while circulating
/// between reflectors as Reed-Solomon shards.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatPayload {
    pub born_epoch_ms: u64,
    pub total_laps: u64,
    pub total_ecc_heals: u64,
    pub total_alu_kills_survived: u32,
    pub active_day: u8,
    pub ota_version: u8,
    pub star_mask: u32,
    pub stars: [i64; 25],
}

impl Default for HeartbeatPayload {
    fn default() -> Self {
        Self {
            born_epoch_ms: 0,
            total_laps: 0,
            total_ecc_heals: 0,
            total_alu_kills_survived: 0,
            active_day: 0,
            ota_version: 1,
            star_mask: 0,
            stars: [0i64; 25],
        }
    }
}

impl HeartbeatPayload {
    pub const SIZE: usize = 36 + (25 * 8); // 236 bytes
    pub const COMPACT_MAGIC: [u8; 4] = *b"HBK1";
    pub const COMPACT_HDR_SIZE: usize = 38;
    pub const VARINT_MAGIC: [u8; 4] = *b"HBK2";

    pub fn encode(&self, out: &mut [u8]) -> usize {
        out[0..8].copy_from_slice(&self.born_epoch_ms.to_be_bytes());
        out[8..16].copy_from_slice(&self.total_laps.to_be_bytes());
        out[16..24].copy_from_slice(&self.total_ecc_heals.to_be_bytes());
        out[24..28].copy_from_slice(&self.total_alu_kills_survived.to_be_bytes());
        out[28] = self.active_day;
        out[29] = self.ota_version;
        out[30..32].copy_from_slice(&[0u8; 2]);
        out[32..36].copy_from_slice(&self.star_mask.to_be_bytes());
        for (i, star) in self.stars.iter().enumerate() {
            let off = 36 + i * 8;
            out[off..off + 8].copy_from_slice(&star.to_be_bytes());
        }
        Self::SIZE
    }

    /// Compact variable-length encoding (`HBK1`): 38 B header + 8 B per solved star bit in `star_mask`.
    /// With 6 solved stars this is 86 bytes instead of 236 bytes, growing +8 B per new star.
    pub fn encode_compact(&self, out: &mut [u8]) -> Option<usize> {
        let mask = self.star_mask & ((1u32 << 25) - 1);
        let needed = Self::COMPACT_HDR_SIZE + (mask.count_ones() as usize) * 8;
        if out.len() < needed {
            return None;
        }
        self.encode_header(out, mask, Self::COMPACT_MAGIC);
        let mut off = Self::COMPACT_HDR_SIZE;
        for (i, star) in self.stars.iter().enumerate() {
            if (mask & (1u32 << i)) != 0 {
                out[off..off + 8].copy_from_slice(&star.to_be_bytes());
                off += 8;
            }
        }
        Some(off)
    }

    fn encode_header(&self, out: &mut [u8], mask: u32, magic: [u8; 4]) {
        out[0..4].copy_from_slice(&magic);
        out[4..12].copy_from_slice(&self.born_epoch_ms.to_be_bytes());
        out[12..20].copy_from_slice(&self.total_laps.to_be_bytes());
        out[20..28].copy_from_slice(&self.total_ecc_heals.to_be_bytes());
        out[28..32].copy_from_slice(&self.total_alu_kills_survived.to_be_bytes());
        out[32] = self.active_day;
        out[33] = self.ota_version;
        out[34..38].copy_from_slice(&mask.to_be_bytes());
    }

    /// HBK2 uses signed ZigZag values followed by unsigned LEB128. Keep
    /// HBK1 when its fixed-width representation is as small or smaller.
    pub fn encode_smallest(&self, out: &mut [u8]) -> Option<usize> {
        let mask = self.star_mask & ((1 << 25) - 1);
        let answers = self
            .stars
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, &v)| ((v as u64) << 1) ^ ((v >> 63) as u64));
        let size: usize = answers
            .clone()
            .map(|n| (64 - n.leading_zeros() as usize).max(1).div_ceil(7))
            .sum();
        if size >= mask.count_ones() as usize * 8 {
            return self.encode_compact(out);
        }
        let end = Self::COMPACT_HDR_SIZE + size;
        if out.len() < end {
            return None;
        }
        self.encode_header(out, mask, Self::VARINT_MAGIC);
        let mut off = Self::COMPACT_HDR_SIZE;
        for mut n in answers {
            while n >= 128 {
                out[off] = (n as u8) | 0x80;
                off += 1;
                n >>= 7;
            }
            out[off] = n as u8;
            off += 1;
        }
        Some(off)
    }

    fn read_answer(inp: &[u8], off: &mut usize) -> Option<i64> {
        let mut n = 0u64;
        for shift in (0..64).step_by(7) {
            let b = *inp.get(*off)?;
            *off += 1;
            // Reject overflow and non-minimal encodings, including a
            // truncated continuation followed by zero RS padding.
            if (shift == 63 && b > 1) || (shift > 0 && b == 0) {
                return None;
            }
            n |= u64::from(b & 0x7f) << shift;
            if b < 128 {
                return Some((n >> 1) as i64 ^ -((n & 1) as i64));
            }
        }
        None
    }

    pub fn decode(inp: &[u8]) -> Option<Self> {
        let variable = inp.starts_with(&Self::VARINT_MAGIC);
        if variable || inp.starts_with(&Self::COMPACT_MAGIC) {
            let mask = u32::from_be_bytes(inp.get(34..38)?.try_into().ok()?) & ((1u32 << 25) - 1);
            let mut stars = [0i64; 25];
            let mut off = Self::COMPACT_HDR_SIZE;
            for (i, slot) in stars.iter_mut().enumerate() {
                if (mask & (1u32 << i)) != 0 {
                    if variable {
                        *slot = Self::read_answer(inp, &mut off)?;
                    } else {
                        *slot = i64::from_be_bytes(inp.get(off..off + 8)?.try_into().ok()?);
                        off += 8;
                    }
                }
            }
            return Some(Self {
                born_epoch_ms: u64::from_be_bytes(inp[4..12].try_into().ok()?),
                total_laps: u64::from_be_bytes(inp[12..20].try_into().ok()?),
                total_ecc_heals: u64::from_be_bytes(inp[20..28].try_into().ok()?),
                total_alu_kills_survived: u32::from_be_bytes(inp[28..32].try_into().ok()?),
                active_day: inp[32],
                ota_version: inp[33],
                star_mask: mask,
                stars,
            });
        }
        if inp.len() < Self::SIZE {
            return None;
        }
        let mut stars = [0i64; 25];
        for (i, slot) in stars.iter_mut().enumerate() {
            let off = 36 + i * 8;
            *slot = i64::from_be_bytes(inp[off..off + 8].try_into().ok()?);
        }
        Some(Self {
            born_epoch_ms: u64::from_be_bytes(inp[0..8].try_into().ok()?),
            total_laps: u64::from_be_bytes(inp[8..16].try_into().ok()?),
            total_ecc_heals: u64::from_be_bytes(inp[16..24].try_into().ok()?),
            total_alu_kills_survived: u32::from_be_bytes(inp[24..28].try_into().ok()?),
            active_day: inp[28],
            ota_version: inp[29],
            star_mask: u32::from_be_bytes(inp[32..36].try_into().ok()?),
            stars,
        })
    }
}

pub const OTA_FLAG_EXEC_ALU: u8 = 0x01;
pub const OTA_FLAG_EXEC_REFLECTOR: u8 = 0x02;
pub const OTA_FLAG_EXEC_SERVER: u8 = 0x04;
pub const OTA_FLAG_NIX_SWITCH: u8 = 0x08;

/// Authenticated "Golden Wave" payload for zero-SSH rolling updates across reflectors and ALU.
///
/// Each node verifies `mac` and a strictly increasing `nonce`, optionally stages
/// the SHA-256-pinned binary (`config_bytes`) for `tag` in a background thread,
/// flips its active version slot, sets its bit in `applied_mask`, and forwards the wave.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtaWavePayload {
    pub target_version: u8,
    pub flags: u8,
    pub nonce: u64,
    pub applied_mask: u8,
    pub config_bytes: [u8; 32],
    pub tag: [u8; 16],
    pub mac: [u8; 32],
}

impl OtaWavePayload {
    pub const LEGACY_SIZE: usize = 76;
    pub const SIZE: usize = 92;

    pub fn set_tag(&mut self, s: &str) {
        self.tag = [0u8; 16];
        let b = s.as_bytes();
        let n = b.len().min(16);
        self.tag[..n].copy_from_slice(&b[..n]);
    }

    pub fn tag_str(&self) -> Option<&str> {
        let len = self.tag.iter().position(|&b| b == 0).unwrap_or(16);
        if len == 0 {
            return None;
        }
        let s = core::str::from_utf8(&self.tag[..len]).ok()?;
        if s.contains("..")
            || !s
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'_'))
        {
            return None;
        }
        Some(s)
    }

    fn signing_body(&self) -> [u8; 58] {
        let mut body = [0u8; 58];
        body[0] = self.target_version;
        body[1] = self.flags;
        body[2..10].copy_from_slice(&self.nonce.to_be_bytes());
        body[10..42].copy_from_slice(&self.config_bytes);
        body[42..58].copy_from_slice(&self.tag);
        body
    }

    pub fn sign(&mut self, secret: &[u8]) {
        let body = self.signing_body();
        self.mac = crate::crypto::hmac_sha256(secret, &body);
    }

    pub fn verify(&self, secret: &[u8]) -> bool {
        let body = self.signing_body();
        if crate::crypto::verify_hmac_sha256(secret, &body, &self.mac) {
            return true;
        }
        // Accept legacy 42-byte signing body when tag is empty (dry-run version flip).
        self.tag == [0u8; 16] && crate::crypto::verify_hmac_sha256(secret, &body[..42], &self.mac)
    }

    pub fn encode(&self, out: &mut [u8]) -> usize {
        out[0] = self.target_version;
        out[1] = self.flags;
        out[2..10].copy_from_slice(&self.nonce.to_be_bytes());
        out[10] = self.applied_mask;
        out[11] = 0;
        out[12..44].copy_from_slice(&self.config_bytes);
        out[44..76].copy_from_slice(&self.mac);
        out[76..92].copy_from_slice(&self.tag);
        Self::SIZE
    }

    pub fn decode(inp: &[u8]) -> Option<Self> {
        if inp.len() < Self::LEGACY_SIZE {
            return None;
        }
        let mut config_bytes = [0u8; 32];
        let mut mac = [0u8; 32];
        let mut tag = [0u8; 16];
        config_bytes.copy_from_slice(&inp[12..44]);
        mac.copy_from_slice(&inp[44..76]);
        if inp.len() >= Self::SIZE {
            tag.copy_from_slice(&inp[76..92]);
        }
        Some(Self {
            target_version: inp[0],
            flags: inp[1],
            nonce: u64::from_be_bytes(inp[2..10].try_into().ok()?),
            applied_mask: inp[10],
            config_bytes,
            tag,
            mac,
        })
    }
}

/// Signed in-band control actions executed without SSH.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ControlAction {
    /// Rewrite the itinerary of `target_ring_id` mid-flight (hibernate, wake, reroute).
    SpliceRoute = 1,
    /// Drain all circulating packets on `target_ring_id` (e.g., abort a stuck workspace).
    AbortRing = 2,
}

impl ControlAction {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::SpliceRoute),
            2 => Some(Self::AbortRing),
            _ => None,
        }
    }
}

/// Authenticated control packet payload (108 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControlPayload {
    pub action: ControlAction,
    pub target_ring_id: u16,
    pub hop_count: u8,
    pub nonce: u64,
    pub hops: [RouteHop; MAX_HOPS],
    pub mac: [u8; 32],
}

impl ControlPayload {
    pub const SIZE: usize = 12 + (MAX_HOPS * 8) + 32; // 108 bytes

    fn signing_body(&self) -> [u8; 76] {
        let mut body = [0u8; 76];
        body[0] = self.action as u8;
        body[1..3].copy_from_slice(&self.target_ring_id.to_be_bytes());
        body[3] = self.hop_count;
        body[4..12].copy_from_slice(&self.nonce.to_be_bytes());
        for (i, hop) in self.hops.iter().enumerate() {
            let mut hbuf = [0u8; 8];
            hop.encode(&mut hbuf);
            body[12 + i * 8..20 + i * 8].copy_from_slice(&hbuf);
        }
        body
    }

    pub fn sign(&mut self, secret: &[u8]) {
        let body = self.signing_body();
        self.mac = crate::crypto::hmac_sha256(secret, &body);
    }

    pub fn verify(&self, secret: &[u8]) -> bool {
        let body = self.signing_body();
        crate::crypto::verify_hmac_sha256(secret, &body, &self.mac)
    }

    pub fn encode(&self, out: &mut [u8]) -> usize {
        let body = self.signing_body();
        out[0..76].copy_from_slice(&body);
        out[76..108].copy_from_slice(&self.mac);
        Self::SIZE
    }

    pub fn decode(inp: &[u8]) -> Option<Self> {
        if inp.len() < Self::SIZE {
            return None;
        }
        let action = ControlAction::from_u8(inp[0])?;
        let target_ring_id = u16::from_be_bytes([inp[1], inp[2]]);
        let hop_count = inp[3];
        let nonce = u64::from_be_bytes(inp[4..12].try_into().ok()?);
        let mut hops = [RouteHop::default(); MAX_HOPS];
        for (i, slot) in hops.iter_mut().enumerate() {
            let hbuf: [u8; 8] = inp[12 + i * 8..20 + i * 8].try_into().ok()?;
            *slot = RouteHop::decode(&hbuf);
        }
        let mut mac = [0u8; 32];
        mac.copy_from_slice(&inp[76..108]);
        Some(Self {
            action,
            target_ring_id,
            hop_count,
            nonce,
            hops,
            mac,
        })
    }
}

/// Source-routed ORBIT datagram with fixed stack-allocated payload buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrbitPacket {
    pub ring_id: u16,
    pub kind: PacketKind,
    pub tier: MemoryTier,
    /// `0` for Eastbound traversal, `1` for Westbound dual-ring interleave.
    pub route_dir: u8,
    pub lap: u64,
    pub stripe_id: u32,
    pub shard_idx: u8,
    pub data_shards: u8,
    pub parity_shards: u8,
    pub hop_count: u8,
    pub hop_idx: u8,
    /// Echo copy of a shard held at Home (`PKT_FLAG_ECHO`).
    pub echo: bool,
    /// Park count (flags bits 1..7): passes round the short loop at this lap while waiting its turn.
    pub park: u8,
    /// Emitter epoch (0 = CLI, else the emitting ALU's boot clock, low 16 bits of ms).
    pub epoch: u16,
    /// Accumulated silicon processing time (microseconds) across hops on this lap.
    pub total_dwell_us: u32,
    pub lap_start_ms: u64,
    pub hops: [RouteHop; MAX_HOPS],
    /// When true, `encode()` emits the compact `ORB2` wire header (64 B for 4 hops vs 112 B `ORB0`).
    /// `decode()` preserves this flag so reflectors seamlessly forward both v1 and v2 packets.
    pub compact: bool,
    pub payload_len: u16,
    pub payload: [u8; MAX_PAYLOAD],
}

impl Default for OrbitPacket {
    fn default() -> Self {
        Self {
            ring_id: RING_HEARTBEAT,
            kind: PacketKind::Heartbeat,
            tier: MemoryTier::Ocean,
            route_dir: 0,
            lap: 0,
            stripe_id: 0,
            shard_idx: 0,
            data_shards: 1,
            parity_shards: 0,
            hop_count: 0,
            hop_idx: 0,
            echo: false,
            park: 0,
            epoch: 0,
            total_dwell_us: 0,
            lap_start_ms: 0,
            hops: [RouteHop::default(); MAX_HOPS],
            compact: false,
            payload_len: 0,
            payload: [0u8; MAX_PAYLOAD],
        }
    }
}

impl OrbitPacket {
    pub fn set_route(&mut self, route: &[RouteHop]) {
        let count = route.len().min(MAX_HOPS);
        self.hop_count = count as u8;
        self.hop_idx = 0;
        self.hops[..count].copy_from_slice(&route[..count]);
    }

    /// Length of the full itinerary: `hop_count`, or for a packet on the short loop (echo or parked,
    /// `hop_count = 2`) the number of leading itinerary entries that are set.
    pub fn full_route_len(&self) -> u8 {
        if !self.echo && self.park == 0 {
            return self.hop_count;
        }
        let n = self.hops.iter().take_while(|h| h.port != 0).count() as u8;
        n.max(self.hop_count)
    }

    pub fn current_hop(&self) -> Option<RouteHop> {
        if self.hop_count == 0 {
            return None;
        }
        let idx = (self.hop_idx as usize) % (self.hop_count as usize);
        Some(self.hops[idx])
    }

    pub fn advance_hop(&mut self) -> Option<RouteHop> {
        if self.hop_count == 0 {
            return None;
        }
        let next = (self.hop_idx as usize + 1) % (self.hop_count as usize);
        self.hop_idx = next as u8;
        Some(self.hops[next])
    }

    fn can_encode_compact(&self) -> bool {
        self.ring_id <= u8::MAX as u16
            && self.lap <= u32::MAX as u64
            && self.stripe_id <= u16::MAX as u32
            && self.shard_idx < 16
            && self.data_shards < 16
            && self.parity_shards < 16
            && self.hop_count as usize <= MAX_HOPS
            && self.hop_idx < 16
            && self.full_route_len() as usize <= MAX_HOPS
            && (self.lap_start_ms >> 48) == 0
    }

    fn encode_compact(&self, buf: &mut [u8]) -> Option<usize> {
        let plen = self.payload_len as usize;
        let route_len = (self.full_route_len() as usize).min(MAX_HOPS);
        let hdr_len = COMPACT_FIXED_SIZE + route_len * 8 + COMPACT_CRC_SIZE;
        if plen > MAX_PAYLOAD || buf.len() < hdr_len + plen {
            return None;
        }
        buf[0..4].copy_from_slice(&MAGIC_COMPACT);
        buf[4] = ((self.kind as u8) & 0x0F)
            | (((self.tier as u8) & 0x03) << 4)
            | ((self.route_dir & 0x01) << 6)
            | (if self.echo { 0x80 } else { 0 });
        buf[5] = self.ring_id as u8;
        buf[6..8].copy_from_slice(&self.payload_len.to_be_bytes());
        buf[8..12].copy_from_slice(&(self.lap as u32).to_be_bytes());
        buf[12..14].copy_from_slice(&(self.stripe_id as u16).to_be_bytes());
        buf[14] = (self.shard_idx & 0x0F) | ((self.data_shards & 0x0F) << 4);
        buf[15] = (self.parity_shards & 0x0F) | ((self.hop_count & 0x0F) << 4);
        buf[16] = (self.hop_idx & 0x0F) | (((route_len as u8) & 0x0F) << 4);
        buf[17] = self.park & PKT_PARK_MAX;
        buf[18..20].copy_from_slice(&self.epoch.to_be_bytes());
        let dwell16 = self.total_dwell_us.min(u16::MAX as u32) as u16;
        buf[20..22].copy_from_slice(&dwell16.to_be_bytes());
        let ts_be = self.lap_start_ms.to_be_bytes();
        buf[22..28].copy_from_slice(&ts_be[2..8]);

        for i in 0..route_len {
            let off = COMPACT_FIXED_SIZE + i * 8;
            let mut hbuf = [0u8; 8];
            self.hops[i].encode(&mut hbuf);
            buf[off..off + 8].copy_from_slice(&hbuf);
        }

        let crc_off = COMPACT_FIXED_SIZE + route_len * 8;
        buf[hdr_len..hdr_len + plen].copy_from_slice(&self.payload[..plen]);
        let crc = crc32_packet(&buf[0..crc_off], &buf[hdr_len..hdr_len + plen]);
        buf[crc_off..crc_off + 4].copy_from_slice(&crc.to_be_bytes());
        Some(hdr_len + plen)
    }

    fn decode_compact(buf: &[u8]) -> Option<Self> {
        if buf.len() < COMPACT_FIXED_SIZE + COMPACT_CRC_SIZE || buf[0..4] != MAGIC_COMPACT {
            return None;
        }
        let route_len = (buf[16] >> 4) as usize;
        if route_len > MAX_HOPS {
            return None;
        }
        let crc_off = COMPACT_FIXED_SIZE + route_len * 8;
        let hdr_len = crc_off + COMPACT_CRC_SIZE;
        if buf.len() < hdr_len {
            return None;
        }
        let payload_len = u16::from_be_bytes([buf[6], buf[7]]);
        let plen = payload_len as usize;
        if plen > MAX_PAYLOAD || buf.len() < hdr_len + plen {
            return None;
        }
        let expected_crc = u32::from_be_bytes(buf[crc_off..crc_off + 4].try_into().ok()?);
        let actual_crc = crc32_packet(&buf[0..crc_off], &buf[hdr_len..hdr_len + plen]);
        if expected_crc != actual_crc {
            return None;
        }

        let kind = PacketKind::from_u8(buf[4] & 0x0F)?;
        let tier = MemoryTier::from_u8((buf[4] >> 4) & 0x03)?;
        let route_dir = (buf[4] >> 6) & 0x01;
        let echo = (buf[4] & 0x80) != 0;

        let mut hops = [RouteHop::default(); MAX_HOPS];
        for (i, slot) in hops.iter_mut().take(route_len).enumerate() {
            let off = COMPACT_FIXED_SIZE + i * 8;
            let hbuf: [u8; 8] = buf[off..off + 8].try_into().ok()?;
            *slot = RouteHop::decode(&hbuf);
        }

        let mut ts_be = [0u8; 8];
        ts_be[2..8].copy_from_slice(&buf[22..28]);

        let mut payload = [0u8; MAX_PAYLOAD];
        payload[..plen].copy_from_slice(&buf[hdr_len..hdr_len + plen]);

        Some(Self {
            ring_id: buf[5] as u16,
            kind,
            tier,
            route_dir,
            lap: u32::from_be_bytes(buf[8..12].try_into().ok()?) as u64,
            stripe_id: u16::from_be_bytes([buf[12], buf[13]]) as u32,
            shard_idx: buf[14] & 0x0F,
            data_shards: buf[14] >> 4,
            parity_shards: buf[15] & 0x0F,
            hop_count: buf[15] >> 4,
            hop_idx: buf[16] & 0x0F,
            echo,
            park: buf[17] & PKT_PARK_MAX,
            epoch: u16::from_be_bytes([buf[18], buf[19]]),
            total_dwell_us: u16::from_be_bytes([buf[20], buf[21]]) as u32,
            lap_start_ms: u64::from_be_bytes(ts_be),
            hops,
            compact: true,
            payload_len,
            payload,
        })
    }

    pub fn encode(&self, buf: &mut [u8]) -> Option<usize> {
        if self.compact && self.can_encode_compact() {
            return self.encode_compact(buf);
        }
        let plen = self.payload_len as usize;
        if plen > MAX_PAYLOAD || buf.len() < HEADER_SIZE + plen {
            return None;
        }
        buf[0..4].copy_from_slice(&MAGIC);
        buf[4] = PROTO_VERSION;
        buf[5] = self.kind as u8;
        buf[6] = self.tier as u8;
        buf[7] = self.route_dir;
        buf[8..10].copy_from_slice(&self.ring_id.to_be_bytes());
        buf[10..12].copy_from_slice(&self.payload_len.to_be_bytes());
        buf[12..20].copy_from_slice(&self.lap.to_be_bytes());
        buf[20..24].copy_from_slice(&self.stripe_id.to_be_bytes());
        buf[24] = self.shard_idx;
        buf[25] = self.data_shards;
        buf[26] = self.parity_shards;
        buf[27] = self.hop_count;
        buf[28] = self.hop_idx;
        buf[29] = (if self.echo { PKT_FLAG_ECHO } else { 0 }) | ((self.park & PKT_PARK_MAX) << 1);
        buf[30..32].copy_from_slice(&self.epoch.to_be_bytes());
        buf[32..36].copy_from_slice(&self.total_dwell_us.to_be_bytes());
        buf[36..44].copy_from_slice(&self.lap_start_ms.to_be_bytes());

        for (i, hop) in self.hops.iter().enumerate() {
            let off = 44 + i * 8;
            let mut hbuf = [0u8; 8];
            hop.encode(&mut hbuf);
            buf[off..off + 8].copy_from_slice(&hbuf);
        }

        buf[HEADER_SIZE..HEADER_SIZE + plen].copy_from_slice(&self.payload[..plen]);

        let crc = crc32_packet(&buf[0..108], &buf[HEADER_SIZE..HEADER_SIZE + plen]);
        buf[108..112].copy_from_slice(&crc.to_be_bytes());

        Some(HEADER_SIZE + plen)
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() >= 4 && buf[0..4] == MAGIC_COMPACT {
            return Self::decode_compact(buf);
        }
        if buf.len() < HEADER_SIZE || buf[0..4] != MAGIC || buf[4] != PROTO_VERSION {
            return None;
        }
        let payload_len = u16::from_be_bytes([buf[10], buf[11]]);
        let plen = payload_len as usize;
        if plen > MAX_PAYLOAD || buf.len() < HEADER_SIZE + plen {
            return None;
        }
        let expected_crc = u32::from_be_bytes([buf[108], buf[109], buf[110], buf[111]]);
        let actual_crc = crc32_packet(&buf[0..108], &buf[HEADER_SIZE..HEADER_SIZE + plen]);
        if expected_crc != actual_crc {
            return None;
        }

        let kind = PacketKind::from_u8(buf[5])?;
        let tier = MemoryTier::from_u8(buf[6])?;

        let mut hops = [RouteHop::default(); MAX_HOPS];
        for (i, slot) in hops.iter_mut().enumerate() {
            let off = 44 + i * 8;
            let hbuf: [u8; 8] = buf[off..off + 8].try_into().ok()?;
            *slot = RouteHop::decode(&hbuf);
        }

        let mut payload = [0u8; MAX_PAYLOAD];
        payload[..plen].copy_from_slice(&buf[HEADER_SIZE..HEADER_SIZE + plen]);

        Some(Self {
            ring_id: u16::from_be_bytes([buf[8], buf[9]]),
            kind,
            tier,
            route_dir: buf[7],
            lap: u64::from_be_bytes(buf[12..20].try_into().ok()?),
            stripe_id: u32::from_be_bytes(buf[20..24].try_into().ok()?),
            shard_idx: buf[24],
            data_shards: buf[25],
            parity_shards: buf[26],
            hop_count: buf[27],
            hop_idx: buf[28],
            echo: (buf[29] & PKT_FLAG_ECHO) != 0,
            park: buf[29] >> 1,
            epoch: u16::from_be_bytes([buf[30], buf[31]]),
            total_dwell_us: u32::from_be_bytes(buf[32..36].try_into().ok()?),
            lap_start_ms: u64::from_be_bytes(buf[36..44].try_into().ok()?),
            hops,
            compact: false,
            payload_len,
            payload,
        })
    }
}

// IEEE 802.3 reflected polynomial. Each successive table advances a
// byte's contribution by another eight zero bits. Generated at compile
// time so the packet path needs no initialization or mutable state.
static CRC32: [[u32; 256]; 4] = {
    let mut tables = [[0; 256]; 4];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut lane = 0;
        while lane < 4 {
            let mut bit = 0;
            while bit < 8 {
                crc = (crc >> 1) ^ (0xEDB8_8320 & (crc & 1).wrapping_neg());
                bit += 1;
            }
            tables[lane][i] = crc;
            lane += 1;
        }
        i += 1;
    }
    tables
};

/// IEEE 802.3 CRC-32 over the fixed header prefix and payload bytes.
fn crc32_packet(hdr: &[u8], payload: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for bytes in [hdr, payload] {
        let mut words = bytes.chunks_exact(4);
        for word in &mut words {
            let [a, b, c, d] = (crc ^ u32::from_le_bytes(word.try_into().unwrap())).to_le_bytes();
            crc = CRC32[3][a as usize]
                ^ CRC32[2][b as usize]
                ^ CRC32[1][c as usize]
                ^ CRC32[0][d as usize];
        }
        for &byte in words.remainder() {
            crc = (crc >> 8) ^ CRC32[0][(crc as u8 ^ byte) as usize];
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_ieee_across_header_and_payload_boundaries() {
        let check = b"123456789";
        for split in 0..=check.len() {
            assert_eq!(crc32_packet(&check[..split], &check[split..]), 0xcbf4_3926);
        }
    }

    #[test]
    fn packet_round_trip_and_crc_tamper_rejection() {
        let mut pkt = OrbitPacket::default();
        pkt.ring_id = 3;
        pkt.kind = PacketKind::DataShard;
        pkt.lap = 42;
        pkt.echo = true;
        pkt.park = 0x55;
        pkt.epoch = 0xBEEF;
        pkt.set_route(&[
            RouteHop::new([127, 0, 0, 1], 9000, 0),
            RouteHop::new([127, 0, 0, 1], 9101, 1),
        ]);
        pkt.payload[..5].copy_from_slice(b"hello");
        pkt.payload_len = 5;

        let mut wire = [0u8; 256];
        let len = pkt.encode(&mut wire).unwrap();
        let decoded = OrbitPacket::decode(&wire[..len]).unwrap();
        assert_eq!(decoded.ring_id, 3);
        assert_eq!(decoded.lap, 42);
        assert!(decoded.echo);
        assert_eq!(decoded.park, 0x55);
        assert_eq!(decoded.epoch, 0xBEEF);
        assert_eq!(&decoded.payload[..5], b"hello");

        // Flip one payload bit and verify CRC rejects the corrupted packet.
        wire[HEADER_SIZE] ^= 0x01;
        assert!(OrbitPacket::decode(&wire[..len]).is_none());
    }

    #[test]
    fn heartbeat_and_signed_control_round_trips() {
        let mut hb = HeartbeatPayload::default();
        hb.born_epoch_ms = 1_700_000_000_000;
        hb.total_laps = 999;
        hb.stars[0] = 83_730;
        hb.star_mask = 1;

        let mut buf = [0u8; HeartbeatPayload::SIZE];
        hb.encode(&mut buf);
        assert_eq!(HeartbeatPayload::decode(&buf).unwrap(), hb);

        let mut ctrl = ControlPayload {
            action: ControlAction::SpliceRoute,
            target_ring_id: RING_HEARTBEAT,
            hop_count: 2,
            nonce: 77,
            hops: [RouteHop::default(); MAX_HOPS],
            mac: [0u8; 32],
        };
        ctrl.hops[0] = RouteHop::new([10, 0, 0, 1], 9101, 1);
        ctrl.hops[1] = RouteHop::new([10, 0, 0, 2], 9102, 2);
        ctrl.sign(b"test-secret");

        let mut cbuf = [0u8; ControlPayload::SIZE];
        ctrl.encode(&mut cbuf);
        let decoded = ControlPayload::decode(&cbuf).unwrap();
        assert!(decoded.verify(b"test-secret"));
        assert!(!decoded.verify(b"wrong-secret"));
    }

    #[test]
    fn ota_wave_signature_verification() {
        let mut wave = OtaWavePayload {
            target_version: 2,
            flags: OTA_FLAG_EXEC_ALU,
            nonce: 12345,
            applied_mask: 0,
            config_bytes: [0xAB; 32],
            tag: [0u8; 16],
            mac: [0u8; 32],
        };
        wave.set_tag("v0.1.5");
        wave.sign(b"ota-key");
        let mut buf = [0u8; OtaWavePayload::SIZE];
        wave.encode(&mut buf);

        let mut decoded = OtaWavePayload::decode(&buf).unwrap();
        assert!(decoded.verify(b"ota-key"));
        assert_eq!(decoded.tag_str(), Some("v0.1.5"));

        // Modifying applied_mask during transit is allowed; target_version and tag are signed.
        decoded.applied_mask |= 0b0010;
        assert!(decoded.verify(b"ota-key"));

        decoded.target_version = 9;
        assert!(!decoded.verify(b"ota-key"));
    }

    #[test]
    fn compact_orb2_packet_round_trip_and_crc() {
        let mut pkt = OrbitPacket::default();
        pkt.compact = true;
        pkt.ring_id = 2;
        pkt.kind = PacketKind::DataShard;
        pkt.tier = MemoryTier::Ocean;
        pkt.route_dir = 1;
        pkt.lap = 1_329_595;
        pkt.stripe_id = CHAMBER_BIT | 7;
        pkt.shard_idx = 2;
        pkt.data_shards = 3;
        pkt.parity_shards = 1;
        pkt.echo = false;
        pkt.park = 3;
        pkt.epoch = 0x1234;
        pkt.total_dwell_us = 48;
        pkt.lap_start_ms = 1_796_500_000_123;
        pkt.set_route(&[
            RouteHop::new([10, 128, 0, 2], 9000, 0),
            RouteHop::new([10, 156, 0, 2], 9001, 1),
            RouteHop::new([10, 146, 0, 2], 9002, 2),
            RouteHop::new([10, 152, 0, 2], 9003, 3),
        ]);
        pkt.payload[..5].copy_from_slice(b"HELLO");
        pkt.payload_len = 5;

        let mut wire = [0u8; 256];
        let len = pkt.encode(&mut wire).unwrap();
        // 64 B ORB2 header for 4 hops + 5 B payload = 69 B (vs 117 B for ORB0!)
        assert_eq!(len, 64 + 5);
        assert_eq!(&wire[0..4], b"ORB2");

        let dec = OrbitPacket::decode(&wire[..len]).unwrap();
        assert!(dec.compact);
        assert_eq!(dec.ring_id, 2);
        assert_eq!(dec.lap, 1_329_595);
        assert_eq!(dec.stripe_id, CHAMBER_BIT | 7);
        assert_eq!(dec.data_shards, 3);
        assert_eq!(dec.parity_shards, 1);
        assert_eq!(dec.park, 3);
        assert_eq!(dec.lap_start_ms, 1_796_500_000_123);
        assert_eq!(dec.full_route_len(), 4);
        assert_eq!(&dec.payload[..5], b"HELLO");

        // Flip a payload byte -> CRC must reject
        wire[64] ^= 0xFF;
        assert!(OrbitPacket::decode(&wire[..len]).is_none());
    }

    #[test]
    fn compact_heartbeat_hbk1_round_trip() {
        let mut hb = HeartbeatPayload {
            born_epoch_ms: 1_796_000_000_000,
            total_laps: 1_329_595,
            total_ecc_heals: 42,
            total_alu_kills_survived: 3,
            active_day: 6,
            ota_version: 2,
            star_mask: 0b11_1111,
            stars: [0; 25],
        };
        hb.stars[0] = 2472;
        hb.stars[1] = 152414;
        hb.stars[2] = 3585;
        hb.stars[3] = 5977;
        hb.stars[4] = 318;
        hb.stars[5] = 1284;

        let mut buf = [0u8; 256];
        let len = hb.encode_compact(&mut buf).unwrap();
        assert_eq!(len, 38 + 6 * 8); // 86 bytes vs 236 bytes!
        let dec = HeartbeatPayload::decode(&buf[..len]).unwrap();
        assert_eq!(dec, hb);
    }

    #[test]
    fn six_star_archive_fits_in_54_bytes() {
        let mut hb = HeartbeatPayload {
            star_mask: 63,
            ..HeartbeatPayload::default()
        };
        hb.stars[..6].copy_from_slice(&[126865256, 22929900, 3585, 5977, 318, 1284]);
        let mut buf = [0; 54];
        assert_eq!(hb.encode_smallest(&mut buf), Some(buf.len()));
        assert_eq!(HeartbeatPayload::decode(&buf), Some(hb));
    }

    #[test]
    fn hbk2_sparse_signed_extremes_and_malformed_input() {
        let mut hb = HeartbeatPayload::default();
        for (i, v) in [
            (0, 0),
            (3, -1),
            (5, 64),
            (7, -65),
            (11, i64::MIN),
            (24, i64::MAX),
        ] {
            hb.star_mask |= 1 << i;
            hb.stars[i] = v;
        }
        let mut buf = [0; 256];
        let n = hb.encode_smallest(&mut buf).unwrap();
        assert_eq!(n, 38 + 26);
        assert_eq!(&buf[..4], b"HBK2");
        assert_eq!(HeartbeatPayload::decode(&buf[..n]), Some(hb));
        for cut in 0..n {
            assert_eq!(HeartbeatPayload::decode(&buf[..cut]), None);
            assert_eq!(hb.encode_smallest(&mut buf[..cut]), None);
        }
        buf[n - 1] = 2;
        assert_eq!(HeartbeatPayload::decode(&buf), None);
        buf[38..40].copy_from_slice(&[0x80, 0]);
        assert_eq!(HeartbeatPayload::decode(&buf), None);
        hb.star_mask = (1 << 25) - 1;
        hb.stars.fill(i64::MIN);
        let n = hb.encode_smallest(&mut buf).unwrap();
        assert_eq!(&buf[..4], b"HBK1");
        assert_eq!(HeartbeatPayload::decode(&buf[..n]), Some(hb));
    }
}
