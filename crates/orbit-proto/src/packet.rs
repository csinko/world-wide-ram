pub const MAGIC: [u8; 4] = *b"ORB0";
pub const PROTO_VERSION: u8 = 1;
pub const MAX_HOPS: usize = 8;
pub const MAX_PAYLOAD: usize = 1024;
pub const HEADER_SIZE: usize = 112;

pub const RING_HEARTBEAT: u16 = 0;
pub const RING_WORKSPACE_BASE: u16 = 1;

/// Physical acoustic L1 register budget: 16 bytes floating in room air at ~35ms RTT.
pub const AIR_CAPACITY_BYTES: usize = 16;
/// Regional L2 BDP budget (~25ms @ 20 Mbps after RS parity).
pub const REGIONAL_CAPACITY_BYTES: usize = 48 * 1024;
/// Transoceanic L3 BDP budget (~400ms @ 50 Mbps after RS parity).
pub const OCEAN_CAPACITY_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MemoryTier {
    Air = 0,
    Regional = 1,
    Ocean = 2,
}

impl MemoryTier {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Air),
            1 => Some(Self::Regional),
            2 => Some(Self::Ocean),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Air => "@air",
            Self::Regional => "@regional",
            Self::Ocean => "@ocean",
        }
    }

    pub fn max_bytes(self) -> usize {
        match self {
            Self::Air => AIR_CAPACITY_BYTES,
            Self::Regional => REGIONAL_CAPACITY_BYTES,
            Self::Ocean => OCEAN_CAPACITY_BYTES,
        }
    }
}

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

/// 16-byte L1 Acoustic Register File ("@air"): literally fits inside ~35ms of room sound waves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AirRegisters {
    pub phase: u8,
    pub round: u8,
    pub flags: u16,
    pub r0: u32,
    pub accum: i64,
}

impl AirRegisters {
    pub fn to_bytes(&self) -> [u8; 16] {
        let mut b = [0u8; 16];
        b[0] = self.phase;
        b[1] = self.round;
        b[2..4].copy_from_slice(&self.flags.to_be_bytes());
        b[4..8].copy_from_slice(&self.r0.to_be_bytes());
        b[8..16].copy_from_slice(&self.accum.to_be_bytes());
        b
    }

    pub fn from_bytes(b: &[u8; 16]) -> Self {
        Self {
            phase: b[0],
            round: b[1],
            flags: u16::from_be_bytes([b[2], b[3]]),
            r0: u32::from_be_bytes([b[4], b[5], b[6], b[7]]),
            accum: i64::from_be_bytes([
                b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
            ]),
        }
    }
}

/// Persistent 25-day Heartbeat Payload (Ring 0) — lives ONLY in circulating photons!
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeartbeatPayload {
    pub born_epoch_ms: u64,
    pub total_laps: u64,
    pub total_ecc_heals: u64,
    pub total_alu_kills_survived: u32,
    pub active_day: u8,
    pub ota_version: u8,
    pub star_mask: u32,
    pub stars: [i64; 25], // 25 days of AoC answers orbiting Earth!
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
    pub const SIZE: usize = 8 + 8 + 8 + 4 + 1 + 1 + 2 + 4 + (25 * 8); // 236 bytes

    pub fn encode(&self, out: &mut [u8]) -> usize {
        out[0..8].copy_from_slice(&self.born_epoch_ms.to_be_bytes());
        out[8..16].copy_from_slice(&self.total_laps.to_be_bytes());
        out[16..24].copy_from_slice(&self.total_ecc_heals.to_be_bytes());
        out[24..28].copy_from_slice(&self.total_alu_kills_survived.to_be_bytes());
        out[28] = self.active_day;
        out[29] = self.ota_version;
        out[30..32].copy_from_slice(&[0u8; 2]);
        out[32..36].copy_from_slice(&self.star_mask.to_be_bytes());
        for (i, s) in self.stars.iter().enumerate() {
            let off = 36 + i * 8;
            out[off..off + 8].copy_from_slice(&s.to_be_bytes());
        }
        Self::SIZE
    }

    pub fn decode(inp: &[u8]) -> Option<Self> {
        if inp.len() < Self::SIZE {
            return None;
        }
        let mut stars = [0i64; 25];
        for i in 0..25 {
            let off = 36 + i * 8;
            stars[i] = i64::from_be_bytes(inp[off..off + 8].try_into().ok()?);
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

/// Cryptographically signed "Golden Wave" Planetary OTA payload (zero SSH!)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OtaWavePayload {
    pub target_version: u8,
    pub flags: u8,
    pub nonce: u64,
    pub applied_mask: u8, // bitmask of continents that flipped live!
    pub config_bytes: [u8; 32],
    pub mac: [u8; 32], // HMAC-SHA256 over target_version || flags || nonce || config_bytes
}

impl OtaWavePayload {
    pub const SIZE: usize = 1 + 1 + 8 + 1 + 1 + 32 + 32; // 76 bytes

    pub fn signing_body(&self) -> [u8; 42] {
        let mut body = [0u8; 42];
        body[0] = self.target_version;
        body[1] = self.flags;
        body[2..10].copy_from_slice(&self.nonce.to_be_bytes());
        body[10..42].copy_from_slice(&self.config_bytes);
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
        out[0] = self.target_version;
        out[1] = self.flags;
        out[2..10].copy_from_slice(&self.nonce.to_be_bytes());
        out[10] = self.applied_mask;
        out[11] = 0;
        out[12..44].copy_from_slice(&self.config_bytes);
        out[44..76].copy_from_slice(&self.mac);
        Self::SIZE
    }

    pub fn decode(inp: &[u8]) -> Option<Self> {
        if inp.len() < Self::SIZE {
            return None;
        }
        let mut config_bytes = [0u8; 32];
        let mut mac = [0u8; 32];
        config_bytes.copy_from_slice(&inp[12..44]);
        mac.copy_from_slice(&inp[44..76]);
        Some(Self {
            target_version: inp[0],
            flags: inp[1],
            nonce: u64::from_be_bytes(inp[2..10].try_into().ok()?),
            applied_mask: inp[10],
            config_bytes,
            mac,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ControlAction {
    /// Rewrite the source-routed itinerary of `target_ring_id` mid-flight (hibernate / wake / reroute).
    SpliceRoute = 1,
    /// Cleanly flush/drop all circulating packets of `target_ring_id` (e.g. abort buggy Ring 1).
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

/// Cryptographically signed zero-SSH control packet for live route changes (hibernate/wake/reroute/abort).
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
    pub const SIZE: usize = 1 + 2 + 1 + 8 + (MAX_HOPS * 8) + 32; // 108 bytes

    fn signing_body(&self) -> [u8; 76] {
        let mut body = [0u8; 76];
        body[0] = self.action as u8;
        body[1..3].copy_from_slice(&self.target_ring_id.to_be_bytes());
        body[3] = self.hop_count;
        body[4..12].copy_from_slice(&self.nonce.to_be_bytes());
        for i in 0..MAX_HOPS {
            let mut hbuf = [0u8; 8];
            self.hops[i].encode(&mut hbuf);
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
        for i in 0..MAX_HOPS {
            let hbuf: [u8; 8] = inp[12 + i * 8..20 + i * 8].try_into().ok()?;
            hops[i] = RouteHop::decode(&hbuf);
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

/// Source-Routed ORBIT Wire Packet (<= 1136 bytes total, zero heap allocation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrbitPacket {
    pub ring_id: u16,
    pub kind: PacketKind,
    pub tier: MemoryTier,
    pub route_dir: u8, // 0 = Eastbound, 1 = Westbound
    pub lap: u64,
    pub stripe_id: u32,
    pub shard_idx: u8,
    pub data_shards: u8,
    pub parity_shards: u8,
    pub hop_count: u8,
    pub hop_idx: u8,
    pub total_dwell_us: u32,
    pub lap_start_ms: u64,
    pub hops: [RouteHop; MAX_HOPS],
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
            total_dwell_us: 0,
            lap_start_ms: 0,
            hops: [RouteHop::default(); MAX_HOPS],
            payload_len: 0,
            payload: [0u8; MAX_PAYLOAD],
        }
    }
}

impl OrbitPacket {
    pub fn set_route(&mut self, route: &[RouteHop]) {
        let n = route.len().min(MAX_HOPS);
        self.hop_count = n as u8;
        self.hop_idx = 0;
        for i in 0..n {
            self.hops[i] = route[i];
        }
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
        self.hop_idx = ((self.hop_idx as usize + 1) % (self.hop_count as usize)) as u8;
        Some(self.hops[self.hop_idx as usize])
    }

    pub fn encode(&self, buf: &mut [u8]) -> Option<usize> {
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
        buf[29..32].copy_from_slice(&[0u8; 3]);
        buf[32..36].copy_from_slice(&self.total_dwell_us.to_be_bytes());
        buf[36..44].copy_from_slice(&self.lap_start_ms.to_be_bytes());

        // 44..108 = 8 hops * 8 bytes = 64 bytes
        for i in 0..MAX_HOPS {
            let off = 44 + i * 8;
            let mut hbuf = [0u8; 8];
            self.hops[i].encode(&mut hbuf);
            buf[off..off + 8].copy_from_slice(&hbuf);
        }

        // Payload starts at 112
        buf[HEADER_SIZE..HEADER_SIZE + plen].copy_from_slice(&self.payload[..plen]);

        // CRC32 over [0..108] + payload stored at [108..112]
        let crc = crc32_packet(&buf[0..108], &buf[HEADER_SIZE..HEADER_SIZE + plen]);
        buf[108..112].copy_from_slice(&crc.to_be_bytes());

        Some(HEADER_SIZE + plen)
    }

    pub fn decode(buf: &[u8]) -> Option<Self> {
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
        for i in 0..MAX_HOPS {
            let off = 44 + i * 8;
            let hbuf: [u8; 8] = buf[off..off + 8].try_into().ok()?;
            hops[i] = RouteHop::decode(&hbuf);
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
            total_dwell_us: u32::from_be_bytes(buf[32..36].try_into().ok()?),
            lap_start_ms: u64::from_be_bytes(buf[36..44].try_into().ok()?),
            hops,
            payload_len,
            payload,
        })
    }
}

fn crc32_packet(hdr: &[u8], payload: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in hdr.iter().chain(payload.iter()) {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}
