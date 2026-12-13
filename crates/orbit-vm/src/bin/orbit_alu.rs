//! ORBIT Stateless ALU (`orbit-alu`).
//!
//! Holds zero persistent puzzle memory. Every byte of the 25-slot heartbeat,
//! active AoC workspace, and 16-byte `@reg` register file circulates through
//! the fiber between four data centers as 4+2 Reed-Solomon UDP shards. A
//! `kill -9` of this process never changes a result; a kill costs a
//! multi-chunk program about one lap. The rules (RFC-0001 section 1.1, each
//! with a regression test below):
//!
//! - (a) exactly-once register chain: every execution step is tagged (`sweep`, `prog` in the
//!   stripe header) and only runs with the registers of exactly the step before it, taken from
//!   the carry cache or adopted from a passing header. A replay after a kill is idempotent;
//! - (b) all 6 shards outside the ALU: a shard about to be held (one of the first k of a stripe
//!   not yet decoded) is first echoed round the short loop (Home -> next reflector -> Home), so
//!   every shard of the stripe is on the wire, in the kernel queue or on the short loop, never
//!   only in this process. A kill leaves the stripe the same 2-shard loss margin as packet loss;
//! - (c) twins never mix: every packet carries this process's 16-bit epoch, shards of two
//!   emitters are never mixed in one decode, and a twin of an already decoded stripe is dropped;
//! - (d) socket handoff: run under `orbit-assassin` (or systemd `StandardInput=socket`) with
//!   `--socket-from-stdin`, the UDP socket outlives the process, so datagrams that arrive during
//!   a restart wait in the kernel queue. The deployed `nix/modules/iowa.nix` unit does not do
//!   this yet: it binds :9000 itself, and shards that reach the closed port are dropped;
//! - (e) order repair: a chunk whose predecessor step has not run yet is parked on the short
//!   loop (park count in Flags bits 1..7) and rejoins behind it; at `PARK_GIVE_UP` it travels
//!   full laps.
//!
//! What this process does hold that the ring cannot rebuild (lost or reset on a kill): visitor
//! hit deltas (`HIT1`) not yet folded into Ring 2, a pending guestbook write (`GBKW`, up to
//! 1.2 s), Ring 0 heal and boot counter increments, an armed outbound splice (1.2 s), and the
//! control/OTA anti-replay nonces (reset to 0 on restart). None of it is puzzle state.
//! Packet loss is outside these rules: 3 of a stripe's 6 shards lost in one lap loses it.
//! Committed answers are logged by slot only; the value stays on the ring (and in telemetry).

use orbit_proto::{
    encode_stripe, reconstruct_stripe, trace, verify_hmac_sha256, ControlAction, ControlPayload,
    GuestbookEntry, GuestbookStripe, HeartbeatPayload, OrbitPacket, OtaStager, OtaWavePayload,
    PacketKind, RouteHop, WebAssetChunk, ASSET_INDEX_HTML, CHAMBER_BIT, DEFAULT_STRIPE_LEN,
    DEFAULT_TOTAL_SHARDS, MAX_HOPS, MAX_RS_DATA_SHARDS, MAX_RS_PARITY_SHARDS, MAX_RS_SHARD_LEN,
    OTA_FLAG_EXEC_ALU, OTA_FLAG_EXEC_SERVER, OTA_FLAG_NIX_SWITCH, RING_GUESTBOOK, RING_HEARTBEAT,
    RING_WEB_CONTENT, WEB_CHUNK_MAX_DATA,
};
use orbit_vm::{execute_workspace_stripe, WorkspaceTag};
use std::env;
use std::fmt::Write;
use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const RING0_SLOTS: usize = 16;
const TRANSIENT_SLOTS: usize = 256;
const INCOMPLETE_STRIPE_TIMEOUT: Duration = Duration::from_millis(5000);
/// Decoded stripes stay as tombstones this long: late shards are absorbed and a twin emitted by
/// another epoch (same ring, stripe and lap) is recognized and dropped.
const COMPLETED_STRIPE_TIMEOUT: Duration = Duration::from_millis(1000);
const CARRY_SLOTS: usize = 16;
/// The register cache is only a shortcut (a miss costs at most a lap, never correctness).
const CARRY_TTL: Duration = Duration::from_secs(10);
const CHAMBER_SLOTS: usize = 32;
/// If a twin chamber on a dual-chamber ring goes missing for this long while its sibling survives,
/// statelessly clone the passing sibling round the short fiber loop (~105 ms phase stagger).
const CHAMBER_MISSING_TIMEOUT: Duration = Duration::from_secs(4);
/// Freshness window for reporting live Ring 0 chambers in telemetry.
const CHAMBER_ALIVE_WINDOW: Duration = Duration::from_secs(2);
const PARITY_HOLD: Duration = Duration::from_secs(10);

// Three reflector endpoints per provider, in eastbound order. Home stays
// in the packet, so switching providers never changes the owning ALU.
type ProviderRoutes = [[SocketAddrV4; 3]; 2];

fn provider_routes(a: &str, b: &str) -> Option<ProviderRoutes> {
    let parse = |s: &str| -> Option<[SocketAddrV4; 3]> {
        s.split(',')
            .map(|v| v.trim().parse().ok())
            .collect::<Option<Vec<_>>>()?
            .try_into()
            .ok()
    };
    let routes = [parse(a)?, parse(b)?];
    for (i, addr) in routes.iter().flatten().enumerate() {
        if addr.port() == 0
            || addr.ip().is_unspecified()
            || routes.iter().flatten().take(i).any(|prev| prev == addr)
        {
            return None;
        }
    }
    Some(routes)
}

#[derive(Default)]
struct AluConfig {
    bind_addr: String,
    socket_from_stdin: bool,
    tel_addr: Option<SocketAddrV4>,
    ota_secret: String,
    compact_wire: bool,
    resilient: bool,
    providers: Option<ProviderRoutes>,
    ring0_rs: Option<(usize, usize)>,
    ring3_rs: Option<(usize, usize)>,
    ring3_single_chamber: bool,
}

fn parse_rs_pair(raw: &str) -> Option<(usize, usize)> {
    let (ks, ms) = raw.split_once('+')?;
    let k: usize = ks.trim().parse().ok()?;
    let m: usize = ms.trim().parse().ok()?;
    if (1..=MAX_RS_DATA_SHARDS).contains(&k)
        && m <= MAX_RS_PARITY_SHARDS
        && k + m <= DEFAULT_TOTAL_SHARDS
    {
        Some((k, m))
    } else {
        None
    }
}

impl AluConfig {
    fn from_env_and_args() -> Self {
        let args: Vec<String> = env::args().collect();
        let bind_addr = arg_val(&args, "--bind")
            .or_else(|| env::var("ORBIT_BIND").ok())
            .unwrap_or_else(|| "127.0.0.1:9000".to_string());
        let tel_str = arg_val(&args, "--telemetry")
            .or_else(|| env::var("ORBIT_TELEMETRY").ok())
            .unwrap_or_else(|| "127.0.0.1:9900".to_string());
        let ota_secret = arg_val(&args, "--ota-secret")
            .or_else(|| env::var("ORBIT_SECRET").ok())
            .unwrap_or_else(|| "orbit-day0-dev-secret".to_string());

        let socket_from_stdin = args.iter().any(|a| a == "--socket-from-stdin")
            || env::var("ORBIT_SOCKET_FROM_STDIN").is_ok_and(|v| v == "1");
        let primary =
            arg_val(&args, "--primary-hops").or_else(|| env::var("ORBIT_PRIMARY_HOPS").ok());
        let secondary =
            arg_val(&args, "--secondary-hops").or_else(|| env::var("ORBIT_SECONDARY_HOPS").ok());
        let providers = match (primary, secondary) {
            (None, None) => None,
            (Some(a), Some(b)) => Some(
                provider_routes(&a, &b)
                    .expect("expected two disjoint lists of three IPv4:port reflectors"),
            ),
            _ => panic!("--primary-hops and --secondary-hops must be set together"),
        };
        let resilient = providers.is_some()
            || args.iter().any(|a| a == "--resilient")
            || env::var("ORBIT_RESILIENT").is_ok_and(|v| v == "1");
        let compact_wire = resilient
            || args.iter().any(|a| a == "--compact-wire")
            || env::var("ORBIT_COMPACT_WIRE").is_ok_and(|v| v == "1");
        let ring0_rs = arg_val(&args, "--ring0-rs")
            .or_else(|| env::var("ORBIT_RING0_RS").ok())
            .and_then(|s| parse_rs_pair(&s));
        let ring3_rs = arg_val(&args, "--ring3-rs")
            .or_else(|| env::var("ORBIT_RING3_RS").ok())
            .and_then(|s| parse_rs_pair(&s));
        let ring3_single_chamber = args.iter().any(|a| a == "--ring3-single-chamber")
            || env::var("ORBIT_RING3_SINGLE_CHAMBER").is_ok_and(|v| v == "1");

        Self {
            bind_addr,
            socket_from_stdin,
            tel_addr: tel_str.parse().ok(),
            ota_secret,
            compact_wire,
            resilient,
            providers,
            ring0_rs,
            ring3_rs,
            ring3_single_chamber,
        }
    }
}

/// Transient shard reassembly buffer; shard payloads are wiped immediately once `k` shards arrive.
/// Completed slots briefly track late trailing shards (up to `STRIPE_TIMEOUT`) so directional
/// asymmetry reordering is absorbed cleanly and only genuine dropped shards increment `ecc_heals`.
struct TransientStripe {
    active: bool,
    completed: bool,
    reconstructed: bool,
    data_shards: u8,
    total_shards: u8,
    ring_id: u16,
    lap: u64,
    stripe_id: u32,
    park: u8,
    epoch: u16,
    received_mask: u8,
    first_seen: Instant,
    template: OrbitPacket,
    shards: [[u8; MAX_RS_SHARD_LEN]; DEFAULT_TOTAL_SHARDS],
}

impl Default for TransientStripe {
    fn default() -> Self {
        Self {
            active: false,
            completed: false,
            reconstructed: false,
            data_shards: 0,
            total_shards: 0,
            ring_id: 0,
            lap: 0,
            stripe_id: 0,
            park: 0,
            epoch: 0,
            received_mask: 0,
            first_seen: Instant::now(),
            template: OrbitPacket::default(),
            shards: [[0u8; MAX_RS_SHARD_LEN]; DEFAULT_TOTAL_SHARDS],
        }
    }
}

impl TransientStripe {
    fn wipe_payloads(&mut self) {
        for shard in &mut self.shards {
            shard.fill(0);
        }
    }

    fn wipe(&mut self) {
        self.active = false;
        self.completed = false;
        self.reconstructed = false;
        self.data_shards = 0;
        self.total_shards = 0;
        self.received_mask = 0;
        self.wipe_payloads();
    }
}

/// Cached registers of one multi-chunk program: the output of step `feeds - 1`, which may only be
/// fed into step `feeds` (step = sweep * total_chunks + chunk_idx). Losing it costs a lap, not a value.
#[derive(Clone, Copy)]
struct ChunkCarry {
    active: bool,
    ring_id: u16,
    prog: u32,
    feeds: u64,
    regs: [u8; 16],
    expires_at: Instant,
}

impl Default for ChunkCarry {
    fn default() -> Self {
        Self {
            active: false,
            ring_id: 0,
            prog: 0,
            feeds: 0,
            regs: [0u8; 16],
            expires_at: Instant::now(),
        }
    }
}

/// Strictly transient dual-chamber liveness timestamps (zero puzzle/web/guestbook bytes).
#[derive(Clone, Copy)]
struct ChamberWatch {
    active: bool,
    ring_id: u16,
    base_stripe_id: u32,
    first_seen: Instant,
    ever_seen: [bool; 2],
    last_seen: [Option<Instant>; 2],
    last_replenish: Option<Instant>,
}

impl Default for ChamberWatch {
    fn default() -> Self {
        Self {
            active: false,
            ring_id: 0,
            base_stripe_id: 0,
            first_seen: Instant::now(),
            ever_seen: [false, false],
            last_seen: [None, None],
            last_replenish: None,
        }
    }
}

/// Strictly transient runtime coordination state (never stores AoC memory across kills).
struct AluRuntime {
    slots: Box<[TransientStripe]>,
    pending_real_heals: [u64; 2],
    parity_until: [Option<Instant>; 4],
    kill_notice_pending: u32,
    transient_star_handoff: Option<(u8, i64, Instant)>,
    last_confirmed_star_mask: u32,
    chunk_carry: [ChunkCarry; CARRY_SLOTS],
    chamber_watch: [ChamberWatch; CHAMBER_SLOTS],
    /// Arrival time of the packet being handled (lets tests drive a simulated clock).
    now: Instant,
    /// Stamped on every packet this process emits (low 16 bits of its boot clock, never 0).
    epoch: u16,
    pending_web_hits: u64,
    last_seen_web_hits: u64,
    pending_guestbook_entry: Option<(GuestbookEntry, Instant)>,
    pending_route_splice: Option<(u16, u8, [RouteHop; MAX_HOPS], Instant)>,
    last_ctrl_nonce: u64,
    last_ota_nonce: u64,
}

impl Default for AluRuntime {
    fn default() -> Self {
        Self::with_epoch(((now_ms() % 0xFFFF) + 1) as u16)
    }
}

impl AluRuntime {
    fn with_epoch(epoch: u16) -> Self {
        let slots = (0..TRANSIENT_SLOTS)
            .map(|_| TransientStripe::default())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            slots,
            pending_real_heals: [0, 0],
            parity_until: [None; 4],
            kill_notice_pending: 1,
            transient_star_handoff: None,
            last_confirmed_star_mask: 0,
            chunk_carry: [ChunkCarry::default(); CARRY_SLOTS],
            chamber_watch: [ChamberWatch::default(); CHAMBER_SLOTS],
            now: Instant::now(),
            epoch,
            pending_web_hits: 0,
            last_seen_web_hits: 0,
            pending_guestbook_entry: None,
            pending_route_splice: None,
            last_ctrl_nonce: 0,
            last_ota_nonce: 0,
        }
    }
}

#[derive(Clone, Copy)]
struct ExpiredStripeInfo {
    ring_id: u16,
    stripe_id: u32,
    lap: u64,
    mask: u8,
    k: u8,
    total: u8,
    age_ms: u128,
}

impl AluRuntime {
    fn parity(&self, cfg: &AluConfig, ring: u16, k: usize, baseline: usize) -> usize {
        if cfg.resilient && self.parity_until[ring as usize].is_some_and(|end| self.now < end) {
            (baseline + 1)
                .min(MAX_RS_PARITY_SHARDS)
                .min(DEFAULT_TOTAL_SHARDS - k)
        } else {
            baseline
        }
    }

    fn finalize_slot(&mut self, slot_i: usize) -> Option<ExpiredStripeInfo> {
        let mut expired = None;
        let slot = &self.slots[slot_i];
        if slot.active {
            // Wait for the full straggler window. A parity shard beating
            // a data shard to Home does not by itself indicate packet loss.
            if matches!(
                slot.ring_id,
                RING_HEARTBEAT | RING_WEB_CONTENT | RING_GUESTBOOK
            ) && self.now.saturating_duration_since(slot.first_seen) >= COMPLETED_STRIPE_TIMEOUT
                && slot.received_mask.count_ones()
                    < u32::from(slot.template.data_shards) + u32::from(slot.template.parity_shards)
            {
                self.parity_until[slot.ring_id as usize] = Some(self.now + PARITY_HOLD);
            }
            if slot.ring_id == RING_HEARTBEAT && slot.completed && slot.reconstructed {
                let data_mask = (1u8 << slot.data_shards) - 1;
                let missing_data = (data_mask & !slot.received_mask).count_ones() as u64;
                if missing_data > 0 {
                    let chamber = ((slot.stripe_id >> 15) & 1) as usize;
                    self.pending_real_heals[chamber] =
                        self.pending_real_heals[chamber].saturating_add(missing_data);
                }
            } else if !slot.completed {
                let info = ExpiredStripeInfo {
                    ring_id: slot.ring_id,
                    stripe_id: slot.stripe_id,
                    lap: slot.lap,
                    mask: slot.received_mask,
                    k: slot.template.data_shards,
                    total: slot
                        .template
                        .data_shards
                        .saturating_add(slot.template.parity_shards),
                    age_ms: self
                        .now
                        .saturating_duration_since(slot.first_seen)
                        .as_millis(),
                };
                eprintln!(
                    "[orbit-alu] WARN incomplete Ring {} stripe={} lap={} mask=0b{:06b} ({}/{}) expired after {}ms",
                    info.ring_id, info.stripe_id, info.lap, info.mask, info.k, info.total, info.age_ms
                );
                expired = Some(info);
            }
        }
        self.slots[slot_i].wipe();
        expired
    }

    fn expire_transient_state_with_tel(
        &mut self,
        now: Instant,
        tel: Option<(&UdpSocket, Option<SocketAddrV4>)>,
    ) {
        self.now = now;
        for i in 0..TRANSIENT_SLOTS {
            if self.slots[i].active {
                let limit = if self.slots[i].completed {
                    COMPLETED_STRIPE_TIMEOUT
                } else {
                    INCOMPLETE_STRIPE_TIMEOUT
                };
                if now.saturating_duration_since(self.slots[i].first_seen) > limit {
                    if let Some(info) = self.finalize_slot(i) {
                        if let Some((sock, tel_addr)) = tel {
                            emit_telemetry(
                                sock,
                                tel_addr,
                                &format!(
                                    r#"{{"event":"stripe_expired","ring_id":{},"stripe_id":{},"lap":{},"mask":{},"k":{},"total":{},"ts":{}}}"#,
                                    info.ring_id,
                                    info.stripe_id,
                                    info.lap,
                                    info.mask,
                                    info.k,
                                    info.total,
                                    now_ms()
                                ),
                            );
                        }
                    }
                }
            }
        }
        if let Some((_, _, exp)) = self.transient_star_handoff {
            if now >= exp {
                self.transient_star_handoff = None;
            }
        }
        for cc in &mut self.chunk_carry {
            if cc.active && now >= cc.expires_at {
                cc.active = false;
            }
        }
        if let Some((_, exp)) = self.pending_guestbook_entry {
            if now >= exp {
                self.pending_guestbook_entry = None;
            }
        }
        if let Some((_, _, _, exp)) = self.pending_route_splice {
            if now >= exp {
                self.pending_route_splice = None;
            }
        }
    }

    #[cfg(test)]
    fn expire_transient_state(&mut self, now: Instant) {
        self.expire_transient_state_with_tel(now, None);
    }

    /// Record arrival of `stripe_id` on `ring_id` and return `Some(missing_chamber)` when its twin
    /// chamber should be statelessly cloned via the short fiber delay loop.
    fn note_chamber_and_maybe_replenish(
        &mut self,
        ring_id: u16,
        stripe_id: u32,
        now: Instant,
        always_dual: bool,
    ) -> Option<usize> {
        let chamber = ((stripe_id >> 15) & 1) as usize;
        let base_id = stripe_id & !CHAMBER_BIT;
        let idx = self
            .chamber_watch
            .iter()
            .position(|w| w.active && w.ring_id == ring_id && w.base_stripe_id == base_id)
            .or_else(|| self.chamber_watch.iter().position(|w| !w.active))
            .unwrap_or(0);
        let w = &mut self.chamber_watch[idx];
        if !w.active || w.ring_id != ring_id || w.base_stripe_id != base_id {
            *w = ChamberWatch {
                active: true,
                ring_id,
                base_stripe_id: base_id,
                first_seen: now,
                ever_seen: [false, false],
                last_seen: [None, None],
                last_replenish: None,
            };
        }
        w.ever_seen[chamber] = true;
        w.last_seen[chamber] = Some(now);

        let other = 1 - chamber;
        let should_maintain_dual = always_dual || w.ever_seen[other];
        if !should_maintain_dual {
            return None;
        }
        if now.saturating_duration_since(w.first_seen) < CHAMBER_MISSING_TIMEOUT {
            return None;
        }
        let other_missing = match w.last_seen[other] {
            None => true,
            Some(ts) => now.saturating_duration_since(ts) >= CHAMBER_MISSING_TIMEOUT,
        };
        let cooldown_ok = match w.last_replenish {
            None => true,
            Some(ts) => now.saturating_duration_since(ts) >= CHAMBER_MISSING_TIMEOUT,
        };
        if other_missing && cooldown_ok {
            w.last_replenish = Some(now);
            Some(other)
        } else {
            None
        }
    }

    fn ring0_chambers_alive(&self, now: Instant) -> u8 {
        self.chamber_watch
            .iter()
            .find(|w| w.active && w.ring_id == RING_HEARTBEAT && w.base_stripe_id == 0)
            .map_or(1, |w| {
                let mut count = 0u8;
                for ts in w.last_seen.into_iter().flatten() {
                    if now.saturating_duration_since(ts) <= CHAMBER_ALIVE_WINDOW {
                        count += 1;
                    }
                }
                count.max(1)
            })
    }

    fn slot_range(ring_id: u16) -> (usize, usize) {
        // Partition slot table so Ring 1/2/3 traffic can never evict the sacred Ring 0 heartbeat.
        if ring_id == RING_HEARTBEAT {
            (0, RING0_SLOTS)
        } else {
            (RING0_SLOTS, TRANSIENT_SLOTS)
        }
    }

    /// Slot of exactly this emission: (ring, stripe, lap, park) and the emitter's epoch, so shards of
    /// two different emissions never meet in one Reed-Solomon decode.
    fn find_slot(&self, pkt: &OrbitPacket) -> Option<usize> {
        let (range_start, range_end) = Self::slot_range(pkt.ring_id);
        (range_start..range_end).find(|&i| {
            let slot = &self.slots[i];
            slot.active
                && slot.ring_id == pkt.ring_id
                && slot.lap == pkt.lap
                && slot.stripe_id == pkt.stripe_id
                && slot.park == pkt.park
                && slot.epoch == pkt.epoch
        })
    }

    /// True if a twin of this stripe (same ring, stripe, lap and park count, emitted by another epoch)
    /// was already decoded here. Twins only arise when a kill lands after an ALU sent a stripe's next
    /// version but before the old version's copies were all consumed; the first decoded twin wins.
    fn twin_done(&self, pkt: &OrbitPacket) -> bool {
        let (range_start, range_end) = Self::slot_range(pkt.ring_id);
        self.slots[range_start..range_end].iter().any(|slot| {
            slot.active
                && slot.completed
                && slot.ring_id == pkt.ring_id
                && slot.lap == pkt.lap
                && slot.stripe_id == pkt.stripe_id
                && slot.park == pkt.park
                && slot.epoch != pkt.epoch
        })
    }

    fn find_or_allocate_slot(&mut self, pkt: &OrbitPacket, now: Instant) -> usize {
        if let Some(i) = self.find_slot(pkt) {
            return i;
        }
        let (range_start, range_end) = Self::slot_range(pkt.ring_id);

        let mut pick = range_start;
        let mut pick_completed = false;
        let mut oldest = now;
        for i in range_start..range_end {
            let slot = &self.slots[i];
            if !slot.active {
                pick = i;
                break;
            }
            if (slot.completed && !pick_completed)
                || (slot.completed == pick_completed && slot.first_seen <= oldest)
            {
                pick_completed = slot.completed;
                oldest = slot.first_seen;
                pick = i;
            }
        }

        self.finalize_slot(pick);
        let slot = &mut self.slots[pick];
        slot.active = true;
        slot.ring_id = pkt.ring_id;
        slot.lap = pkt.lap;
        slot.stripe_id = pkt.stripe_id;
        slot.park = pkt.park;
        slot.epoch = pkt.epoch;
        slot.first_seen = now;
        slot.template = *pkt;
        slot.template.payload.fill(0); // metadata only, including completed tombstones
        pick
    }

    fn carry_get(&self, ring_id: u16, prog: u32) -> Option<ChunkCarry> {
        self.chunk_carry
            .iter()
            .find(|c| c.active && c.ring_id == ring_id && c.prog == prog)
            .copied()
    }

    /// Remember registers that feed step `feeds` of program `prog` (only ever moves forward).
    fn carry_put(&mut self, ring_id: u16, prog: u32, feeds: u64, regs: [u8; 16], now: Instant) {
        let i = self
            .chunk_carry
            .iter()
            .position(|c| c.active && c.ring_id == ring_id && c.prog == prog)
            .or_else(|| self.chunk_carry.iter().position(|c| !c.active))
            .unwrap_or_else(|| {
                (0..CARRY_SLOTS)
                    .min_by_key(|&i| self.chunk_carry[i].expires_at)
                    .unwrap_or(0)
            });
        let c = &mut self.chunk_carry[i];
        if c.active && c.ring_id == ring_id && c.prog == prog && c.feeds > feeds {
            return;
        }
        *c = ChunkCarry {
            active: true,
            ring_id,
            prog,
            feeds,
            regs,
            expires_at: now + CARRY_TTL,
        };
    }
}

fn main() {
    let cfg = AluConfig::from_env_and_args();
    let (sock, inherited) = home_socket(&cfg);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(25)));

    let pid = std::process::id();
    eprintln!(
        "[orbit-alu pid={pid}] listening on {} (0 bytes persistent RAM{})",
        sock.local_addr()
            .map_or_else(|_| cfg.bind_addr.clone(), |a| a.to_string()),
        if inherited {
            ", socket handed in on stdin"
        } else {
            ""
        }
    );
    let mut ota = OtaStager::new();
    let mut rt = AluRuntime::default();
    emit_telemetry(
        &sock,
        cfg.tel_addr,
        &format!(
            r#"{{"event":"alu_boot","pid":{pid},"epoch":{},"ts":{}}}"#,
            rt.epoch,
            now_ms()
        ),
    );
    let mut rx_buf = [0u8; 2048];
    let mut tx_buf = [0u8; 2048];

    loop {
        if ota.should_rollback_now() {
            release_socket(sock, inherited);
            ota.exec_in_place(false);
        }

        // Peek first: a stripe shard stays in the kernel queue (which survives a SIGKILL, see
        // `home_socket`) until its echo is on the wire, so no instant exists where a shard lives only
        // in this process.
        let (n, _src) = match sock.peek_from(&mut rx_buf) {
            Ok(v) => v,
            Err(_) => {
                rt.expire_transient_state_with_tel(Instant::now(), Some((&sock, cfg.tel_addr)));
                if ota.is_ready_to_exec() {
                    release_socket(sock, inherited);
                    ota.exec_in_place(true);
                }
                continue;
            }
        };

        let start = Instant::now();
        rt.expire_transient_state_with_tel(start, Some((&sock, cfg.tel_addr)));

        // Authenticated Mission Control impulses for Ring 2 hit counter and Ring 3 guestbook.
        if n >= 8 && &rx_buf[0..4] == b"HIT1" {
            let _ = sock.recv_from(&mut rx_buf);
            let delta = u32::from_be_bytes([rx_buf[4], rx_buf[5], rx_buf[6], rx_buf[7]]) as u64;
            rt.pending_web_hits = rt.pending_web_hits.saturating_add(delta.min(100_000));
            continue;
        }
        if n >= 38 && &rx_buf[0..4] == b"GBKW" {
            let _ = sock.recv_from(&mut rx_buf);
            handle_guestbook_write(&cfg, &mut rt, &rx_buf[..n]);
            continue;
        }

        let decoded = OrbitPacket::decode(&rx_buf[..n]);
        if let Some(ref pkt) = decoded {
            if !matches!(pkt.kind, PacketKind::Control | PacketKind::OtaWave) {
                echo_on_arrival(&sock, &rt, pkt, &mut tx_buf);
            }
        }
        if sock.recv_from(&mut rx_buf).is_err() {
            continue;
        }
        let Some(pkt) = decoded else {
            continue;
        };

        match pkt.kind {
            PacketKind::Control => handle_control(&sock, &cfg, &mut rt, &pkt),
            PacketKind::OtaWave => handle_ota_return(&sock, &cfg, &mut rt, &ota, &pkt),
            _ => {
                let completed_hb =
                    handle_stripe_shard(&sock, &cfg, &mut rt, &pkt, start, &mut tx_buf);
                if completed_hb {
                    ota.record_healthy_packet();
                }
            }
        }
    }
}

/// Home's UDP socket. Supports:
/// - systemd socket activation (`LISTEN_FDS >= 1`, `LISTEN_PID == pid`, fd 3), so UDP :9000 stays
///   open in the kernel across systemd restarts and NixOS OTA switches;
/// - `--socket-from-stdin` / `ORBIT_SOCKET_FROM_STDIN=1` (fd 0, handed in by `orbit-assassin`);
/// - otherwise binds `--bind` directly.
fn home_socket(cfg: &AluConfig) -> (UdpSocket, bool) {
    use std::os::fd::FromRawFd;
    let systemd_fd = env::var("LISTEN_FDS")
        .ok()
        .and_then(|v| v.parse::<u32>().ok())
        .filter(|&n| n >= 1)
        .and_then(|_| {
            let lpid = env::var("LISTEN_PID").ok()?.parse::<u32>().ok()?;
            (lpid == std::process::id()).then_some(3i32)
        });
    if let Some(fd) = systemd_fd {
        // SAFETY: systemd passed listening UDP socket on fd 3 (`SD_LISTEN_FDS_START`) to this PID.
        let sock = unsafe { UdpSocket::from_raw_fd(fd) };
        if sock.local_addr().is_ok() {
            return (sock, true);
        }
        std::mem::forget(sock);
    }
    if cfg.socket_from_stdin {
        // SAFETY: fd 0 is owned by this process for its whole life and is not used as stdin anywhere.
        let sock = unsafe { UdpSocket::from_raw_fd(0) };
        if sock.local_addr().is_ok() {
            return (sock, true);
        }
        std::mem::forget(sock);
        eprintln!(
            "[orbit-alu] --socket-from-stdin: fd 0 is not a UDP socket; binding {}",
            cfg.bind_addr
        );
    }
    let sock = UdpSocket::bind(&cfg.bind_addr).expect("failed to bind orbit-alu UDP socket");
    (sock, false)
}

/// Before an OTA re-exec: a handed-in socket stays open on fd 0 for the new image.
fn release_socket(sock: UdpSocket, inherited: bool) {
    if inherited {
        std::mem::forget(sock);
    } else {
        drop(sock);
    }
}

fn handle_control(sock: &UdpSocket, cfg: &AluConfig, rt: &mut AluRuntime, pkt: &OrbitPacket) {
    let Some(ctrl) = ControlPayload::decode(&pkt.payload[..pkt.payload_len as usize]) else {
        return;
    };
    if !ctrl.verify(cfg.ota_secret.as_bytes()) || ctrl.nonce <= rt.last_ctrl_nonce {
        return;
    }
    rt.last_ctrl_nonce = ctrl.nonce;

    if ctrl.action == ControlAction::SpliceRoute && ctrl.hop_count >= 2 {
        let hc = ctrl.hop_count.min(MAX_HOPS as u8);
        rt.pending_route_splice = Some((
            ctrl.target_ring_id,
            hc,
            ctrl.hops,
            Instant::now() + Duration::from_millis(1200),
        ));
        let has_home = ctrl.hops[..hc as usize].iter().any(|h| h.region_id == 0);
        let mode = if has_home { "active" } else { "hibernating" };
        let ids: Vec<String> = ctrl.hops[..hc as usize]
            .iter()
            .map(|h| h.region_id.to_string())
            .collect();

        eprintln!(
            "[orbit-alu] armed outbound SpliceRoute ring={} hops=[{}] mode={mode}",
            ctrl.target_ring_id,
            ids.join(",")
        );
        emit_telemetry(
            sock,
            cfg.tel_addr,
            &format!(
                r#"{{"event":"route_spliced","region":"home","ring_id":{},"hop_ids":[{}],"mode":"{mode}","ts":{}}}"#,
                ctrl.target_ring_id,
                ids.join(","),
                now_ms()
            ),
        );
    }
}

fn handle_ota_return(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    ota: &OtaStager,
    pkt: &OrbitPacket,
) {
    let Some(wave) = OtaWavePayload::decode(&pkt.payload[..pkt.payload_len as usize]) else {
        return;
    };
    let valid = wave.verify(cfg.ota_secret.as_bytes());
    let rtt_ms = now_ms().saturating_sub(pkt.lap_start_ms);

    eprintln!(
        "[orbit-alu] golden wave v{} returned in {}ms (valid={} flags=0x{:02x} mask=0b{:04b} tag={:?})",
        wave.target_version,
        rtt_ms,
        valid,
        wave.flags,
        wave.applied_mask,
        wave.tag_str()
    );

    if valid && wave.nonce > rt.last_ota_nonce {
        rt.last_ota_nonce = wave.nonce;
        if let Some(tag) = wave.tag_str() {
            if (wave.flags & OTA_FLAG_EXEC_ALU) != 0 {
                ota.stage_self_binary(tag, "orbit-alu", wave.config_bytes);
            }
            if (wave.flags & OTA_FLAG_EXEC_SERVER) != 0 {
                ota.stage_server_mjs(tag, wave.config_bytes);
            }
            if (wave.flags & OTA_FLAG_NIX_SWITCH) != 0 {
                ota.stage_nix_closure(wave.config_bytes, tag);
            }
        }
    }

    emit_telemetry(
        sock,
        cfg.tel_addr,
        &format!(
            r#"{{"event":"ota_complete","version":{},"rtt_ms":{},"applied_mask":{},"valid":{},"ts":{}}}"#,
            wave.target_version,
            rtt_ms,
            wave.applied_mask,
            valid,
            now_ms()
        ),
    );
}

fn handle_stripe_shard(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    pkt: &OrbitPacket,
    start: Instant,
    tx_buf: &mut [u8; 2048],
) -> bool {
    let k = (pkt.data_shards as usize).clamp(1, MAX_RS_DATA_SHARDS);
    let m = (pkt.parity_shards as usize).min(MAX_RS_PARITY_SHARDS);
    let total = k + m;
    let shard_idx = pkt.shard_idx as usize;

    if total > DEFAULT_TOTAL_SHARDS
        || shard_idx >= total
        || (pkt.payload_len as usize) > MAX_RS_SHARD_LEN
    {
        return false;
    }

    if trace::enabled() {
        trace::emit(
            sock,
            &format!(
                r#"{{"tr":"rx","node":0,"ring":{},"stripe":{},"shard":{},"lap":{},"park":{},"kind":{},"dir":{},"echo":{},"ep":{},"fate":"alu","t":{}}}"#,
                pkt.ring_id,
                pkt.stripe_id,
                pkt.shard_idx,
                pkt.lap,
                pkt.park,
                pkt.kind as u8,
                pkt.route_dir,
                pkt.echo,
                pkt.epoch,
                trace::now_us()
            ),
        );
    }

    // An echo of this process's own emission can only join its slot (or its tombstone): if that slot
    // is gone the stripe went round long ago. An echo of another epoch's emission may start a slot:
    // after a kill it is how the next ALU recovers the shards the dead one held.
    let slot_i = if pkt.echo && pkt.epoch == rt.epoch {
        match rt.find_slot(pkt) {
            Some(i) => i,
            None => return false,
        }
    } else {
        rt.find_or_allocate_slot(pkt, start)
    };
    let bit = 1u8 << shard_idx;
    if (rt.slots[slot_i].received_mask & bit) != 0 {
        return false;
    }
    rt.slots[slot_i].received_mask |= bit;

    // Absorb late trailing shards from an already-decoded stripe (kept as a tombstone until it expires).
    if rt.slots[slot_i].completed {
        return false;
    }

    let plen = pkt.payload_len as usize;
    rt.slots[slot_i].shards[shard_idx][..plen].copy_from_slice(&pkt.payload[..plen]);

    // Trigger reconstruction the moment any `k` shards arrive out of `k + m` (each one was already
    // echoed by `echo_on_arrival`, so all `k + m` distinct shards stay outside this process).
    let held = rt.slots[slot_i].received_mask.count_ones() as usize;
    if held != k {
        return false;
    }

    let mut present: [Option<&[u8]>; DEFAULT_TOTAL_SHARDS] = [None; DEFAULT_TOTAL_SHARDS];
    let shard_len = (rt.slots[slot_i].template.payload_len as usize).clamp(1, MAX_RS_SHARD_LEN);
    for (i, entry) in present.iter_mut().take(total).enumerate() {
        if (rt.slots[slot_i].received_mask & (1u8 << i)) != 0 {
            *entry = Some(&rt.slots[slot_i].shards[i][..shard_len]);
        }
    }

    let mut d = [[0u8; MAX_RS_SHARD_LEN]; MAX_RS_DATA_SHARDS];
    let healed = {
        let [d0, d1, d2, d3] = &mut d;
        let mut out_refs: [&mut [u8]; MAX_RS_DATA_SHARDS] = [
            &mut d0[..shard_len],
            &mut d1[..shard_len],
            &mut d2[..shard_len],
            &mut d3[..shard_len],
        ];
        match reconstruct_stripe(k, m, &present[..total], &mut out_refs[..k]) {
            Ok(h) => h,
            Err(_) => {
                rt.slots[slot_i].wipe();
                return false;
            }
        }
    };

    if trace::enabled() {
        trace::emit(
            sock,
            &format!(
                r#"{{"tr":"decode","ring":{},"stripe":{},"lap":{},"park":{},"ep":{},"mask":{},"healed":{healed},"t":{}}}"#,
                pkt.ring_id,
                pkt.stripe_id,
                pkt.lap,
                pkt.park,
                pkt.epoch,
                rt.slots[slot_i].received_mask,
                trace::now_us()
            ),
        );
    }

    let mut stripe_buf = [0u8; DEFAULT_STRIPE_LEN];
    for (i, shard) in d.iter().take(k).enumerate() {
        let off = i * shard_len;
        if off < DEFAULT_STRIPE_LEN {
            let copy_len = shard_len.min(DEFAULT_STRIPE_LEN - off);
            stripe_buf[off..off + copy_len].copy_from_slice(&shard[..copy_len]);
        }
    }

    let mut tmpl = rt.slots[slot_i].template;
    let twin = rt.twin_done(&tmpl);
    // The slot may have been started by a short-loop copy (echo or parked pass): restore its full
    // itinerary before anything re-emits it. The park count stays (a parked stripe needs it).
    tmpl.hop_count = tmpl.full_route_len();
    tmpl.echo = false;
    rt.slots[slot_i].wipe_payloads();
    rt.slots[slot_i].completed = true;
    rt.slots[slot_i].reconstructed = healed > 0;
    rt.slots[slot_i].data_shards = k as u8;
    rt.slots[slot_i].total_shards = total as u8;
    rt.now = start;

    if twin {
        // The other emission of this (ring, stripe, lap) already went round: drop this copy.
        trace_skip(sock, &tmpl, "twin");
        return false;
    }

    if tmpl.ring_id == RING_HEARTBEAT {
        process_heartbeat_stripe(
            sock,
            cfg,
            rt,
            &tmpl,
            &mut stripe_buf,
            k,
            m,
            healed,
            start,
            tx_buf,
        );
        return true;
    } else if tmpl.ring_id == RING_WEB_CONTENT {
        process_web_stripe(sock, cfg, rt, &tmpl, &mut stripe_buf, k, m, healed, tx_buf);
    } else if tmpl.ring_id == RING_GUESTBOOK {
        process_guestbook_stripe(sock, cfg, rt, &tmpl, &mut stripe_buf, k, m, healed, tx_buf);
    } else {
        process_workspace_stripe(sock, cfg, rt, &tmpl, &mut stripe_buf, k, m, healed, tx_buf);
    }
    false
}

/// Format of signed Mission Control -> ALU guestbook impulse:
/// `b"GBKW" (4) || name_len (1) || msg_len (1) || name || msg || hmac_sha256 (32)`
fn handle_guestbook_write(cfg: &AluConfig, rt: &mut AluRuntime, buf: &[u8]) {
    let nlen = buf[4] as usize;
    let mlen = buf[5] as usize;
    let body_end = 6 + nlen + mlen;
    if buf.len() < body_end + 32 {
        return;
    }
    let mac: &[u8; 32] = match buf[body_end..body_end + 32].try_into() {
        Ok(m) => m,
        Err(_) => return,
    };
    if !verify_hmac_sha256(cfg.ota_secret.as_bytes(), &buf[0..body_end], mac) {
        return;
    }
    let raw_name = &buf[6..6 + nlen];
    let raw_msg = &buf[6 + nlen..body_end];
    if let Some(entry) = GuestbookEntry::sanitized(now_ms(), 0, raw_name, raw_msg) {
        rt.pending_guestbook_entry = Some((entry, Instant::now() + Duration::from_millis(1200)));
    }
}

fn reflectors_support_orb2(pkt: &OrbitPacket) -> bool {
    if pkt.compact {
        return true;
    }
    let hc = (pkt.full_route_len() as usize).min(orbit_proto::MAX_HOPS);
    if hc < 2 {
        return false;
    }
    let mut seen_reflector = false;
    for hop in &pkt.hops[..hc] {
        if hop.region_id != 0 {
            seen_reflector = true;
            if hop.ota_version < 3 {
                return false;
            }
        }
    }
    seen_reflector
}

/// Give chamber B a second circuit through the three reflectors before
/// returning to Home. No timer, retained payload or new wire flag. Normalize
/// a returning long route first, including when B has to regenerate A.
fn chamber_route(cfg: &AluConfig, pkt: &mut OrbitPacket) {
    if !cfg.resilient || pkt.hops[0].region_id != 0 || !matches!(pkt.hop_count, 4 | 7) {
        return;
    }
    let endpoint = |h: &RouteHop| SocketAddrV4::new(Ipv4Addr::from(h.ipv4), h.port);
    if pkt.hop_count == 7
        && !pkt.hops[1..4]
            .iter()
            .zip(&pkt.hops[4..7])
            .all(|(a, b)| a.region_id == b.region_id && endpoint(a) == endpoint(b))
    {
        return;
    }
    if pkt.hops[1..4].iter().any(|h| h.region_id == 0) {
        return;
    }
    if pkt.route_dir == 1 {
        pkt.hops[1..4].reverse();
        pkt.route_dir = 0;
    }
    let b = (pkt.stripe_id & CHAMBER_BIT != 0) as usize;
    if let Some(routes) = cfg.providers {
        // Respect a signed splice to a new itinerary outside the configured pair.
        if routes.iter().any(|route| {
            pkt.hops[1..4]
                .iter()
                .map(endpoint)
                .eq(route.iter().copied())
        }) {
            for (hop, dst) in pkt.hops[1..4].iter_mut().zip(routes[b]) {
                if endpoint(hop) != dst {
                    *hop = RouteHop::new(dst.ip().octets(), dst.port(), hop.region_id);
                    pkt.compact = false; // negotiate ORB2 on this provider first
                }
            }
        }
    }
    if b == 1 {
        pkt.hops.copy_within(1..4, 4);
        pkt.hop_count = 7;
    } else {
        pkt.hops[4..].fill(RouteHop::default());
        pkt.hop_count = 4;
    }
}

fn persistent_route(cfg: &AluConfig, rt: &AluRuntime, pkt: &mut OrbitPacket) {
    if let Some((ring, count, hops, _)) = rt.pending_route_splice {
        if ring == pkt.ring_id {
            pkt.hop_count = count;
            pkt.hops = hops;
            pkt.route_dir = 0;
            pkt.compact = false;
        }
    }
    chamber_route(cfg, pkt);
    if cfg.compact_wire && reflectors_support_orb2(pkt) {
        pkt.compact = true;
    }
}

#[allow(clippy::too_many_arguments)]
fn process_web_stripe(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    tmpl: &OrbitPacket,
    stripe_buf: &mut [u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    healed: usize,
    tx_buf: &mut [u8; 2048],
) {
    let Some(mut chunk) = WebAssetChunk::decode(stripe_buf) else {
        return;
    };
    if chunk.asset_id == ASSET_INDEX_HTML && chunk.chunk_idx == 0 {
        let synced = chunk
            .visitor_hits
            .max(rt.last_seen_web_hits)
            .saturating_add(rt.pending_web_hits);
        rt.pending_web_hits = 0;
        rt.last_seen_web_hits = synced;
        if synced != chunk.visitor_hits {
            chunk.visitor_hits = synced;
            let _ = chunk.encode(stripe_buf);
        }
    }

    let now = now_ms();
    let lap = tmpl.lap + 1;
    let mut out_tmpl = *tmpl;
    persistent_route(cfg, rt, &mut out_tmpl);
    let m = if cfg.resilient && k == 4 && m > 0 {
        rt.parity(cfg, RING_WEB_CONTENT, k, 1)
    } else {
        m
    };
    retransmit_rs_stripe(sock, rt.epoch, &out_tmpl, stripe_buf, k, m, now, tx_buf);
    maybe_replenish_twin(
        sock, cfg, rt, &out_tmpl, stripe_buf, k, m, now, false, tx_buf,
    );

    // Emit the passing wave chunk to Mission Control (`WWWB` binary datagram, zero local cache).
    if let Some(tel) = cfg.tel_addr {
        let dlen = chunk.data_len as usize;
        let mut frame = [0u8; 27 + WEB_CHUNK_MAX_DATA];
        frame[0..4].copy_from_slice(b"WWWB");
        frame[4..12].copy_from_slice(&lap.to_be_bytes());
        frame[12] = healed.min(255) as u8;
        frame[13] = chunk.asset_id;
        frame[14] = chunk.chunk_idx;
        frame[15] = chunk.total_chunks;
        frame[16] = chunk.encoding;
        frame[17..25].copy_from_slice(&chunk.visitor_hits.to_be_bytes());
        frame[25..27].copy_from_slice(&chunk.data_len.to_be_bytes());
        frame[27..27 + dlen].copy_from_slice(&chunk.data[..dlen]);
        let _ = sock.send_to(&frame[..27 + dlen], tel);
    }
}

#[allow(clippy::too_many_arguments)]
fn process_guestbook_stripe(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    tmpl: &OrbitPacket,
    stripe_buf: &mut [u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    healed: usize,
    tx_buf: &mut [u8; 2048],
) {
    if cfg.ring3_single_chamber && (tmpl.stripe_id & CHAMBER_BIT) != 0 {
        return;
    }
    let Some(mut gb) = GuestbookStripe::decode(stripe_buf) else {
        return;
    };
    let lap = tmpl.lap + 1;
    // Apply pending guestbook write to both Chamber A and Chamber B (expire after 1.2s so both see it once).
    if let Some((mut entry, exp)) = rt.pending_guestbook_entry {
        let already_present = (0..gb.count as usize).any(|i| {
            let e = gb.entries[i];
            (e.ts_ms / 1000 == entry.ts_ms / 1000) && e.name == entry.name && e.msg == entry.msg
        });
        if !already_present {
            entry.lap_signed = lap;
            gb.push(entry);
        }
        if Instant::now() >= exp {
            rt.pending_guestbook_entry = None;
        }
    }

    let (out_k, out_m) = cfg
        .ring3_rs
        .unwrap_or(if cfg.resilient { (1, 1) } else { (k, m) });
    let used_len = if cfg.compact_wire {
        let Some(n) = gb.encode_compact(stripe_buf) else {
            return;
        };
        stripe_buf[n..].fill(0);
        n
    } else {
        let Some(n) = gb.encode(stripe_buf) else {
            return;
        };
        n
    };
    let needed_shard = used_len.div_ceil(out_k);
    let (out_k, out_m, shard_len) = if needed_shard <= MAX_RS_SHARD_LEN {
        (out_k, out_m, needed_shard.max(1))
    } else {
        // Fallback to minimum k that fits MAX_RS_SHARD_LEN
        let min_k = used_len
            .div_ceil(MAX_RS_SHARD_LEN)
            .clamp(1, MAX_RS_DATA_SHARDS);
        let fit_m = out_m.min(DEFAULT_TOTAL_SHARDS - min_k);
        (min_k, fit_m, used_len.div_ceil(min_k).max(1))
    };

    let now = now_ms();
    let mut out_tmpl = *tmpl;
    out_tmpl.payload_len = shard_len as u16;
    persistent_route(cfg, rt, &mut out_tmpl);
    let out_m = rt.parity(cfg, RING_GUESTBOOK, out_k, out_m);
    retransmit_rs_stripe(
        sock, rt.epoch, &out_tmpl, stripe_buf, out_k, out_m, now, tx_buf,
    );
    maybe_replenish_twin(
        sock,
        cfg,
        rt,
        &out_tmpl,
        stripe_buf,
        out_k,
        out_m,
        now,
        !cfg.ring3_single_chamber,
        tx_buf,
    );

    // Emit the passing Ring 3 guestbook wave to Mission Control (`WWGB` binary datagram).
    if let Some(tel) = cfg.tel_addr {
        let mut frame = [0u8; 13 + 1040];
        frame[0..4].copy_from_slice(b"WWGB");
        frame[4..12].copy_from_slice(&lap.to_be_bytes());
        frame[12] = healed.min(255) as u8;
        if let Some(len) = gb.encode(&mut frame[13..]) {
            let _ = sock.send_to(&frame[..13 + len], tel);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn process_heartbeat_stripe(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    tmpl: &OrbitPacket,
    stripe_buf: &mut [u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    healed: usize,
    start: Instant,
    tx_buf: &mut [u8; 2048],
) {
    let available = (k * tmpl.payload_len as usize).min(stripe_buf.len());
    let Some(mut hb) = HeartbeatPayload::decode(&stripe_buf[..available]) else {
        return;
    };

    hb.total_laps += 1;
    let chamber = ((tmpl.stripe_id >> 15) & 1) as usize;
    let confirmed_heals = rt.pending_real_heals[chamber];
    rt.pending_real_heals[chamber] = 0;
    hb.total_ecc_heals += confirmed_heals;
    let _ = healed;
    if rt.kill_notice_pending > 0 {
        hb.total_alu_kills_survived += rt.kill_notice_pending;
        rt.kill_notice_pending = 0;
    }
    if let Some((day, ans, _)) = rt.transient_star_handoff {
        if (1..=25).contains(&day) {
            hb.stars[(day - 1) as usize] = ans;
            hb.star_mask |= 1u32 << (day - 1);
            hb.active_day = day;
        }
    }
    rt.last_confirmed_star_mask = hb.star_mask;
    let (out_k, out_m) = cfg
        .ring0_rs
        .unwrap_or(if cfg.resilient { (1, 2) } else { (k, m) });
    let used_len = if cfg.compact_wire {
        let encoded = if cfg.resilient {
            hb.encode_smallest(stripe_buf)
        } else {
            hb.encode_compact(stripe_buf)
        };
        let Some(n) = encoded else {
            return;
        };
        stripe_buf[n..].fill(0);
        n
    } else {
        hb.encode(stripe_buf)
    };
    let shard_len = used_len.div_ceil(out_k).clamp(1, MAX_RS_SHARD_LEN);

    let now = now_ms();
    let rtt_ms = if tmpl.lap_start_ms > 0 {
        now.saturating_sub(tmpl.lap_start_ms)
    } else {
        0
    };
    let total_dwell = tmpl
        .total_dwell_us
        .saturating_add(start.elapsed().as_micros() as u32);
    let duty_pct = if rtt_ms > 0 {
        let total_us = (rtt_ms as f64) * 1000.0;
        ((total_us - total_dwell as f64).max(0.0) / total_us) * 100.0
    } else {
        99.96
    };

    let mut out_tmpl = *tmpl;
    out_tmpl.payload_len = shard_len as u16;
    persistent_route(cfg, rt, &mut out_tmpl);
    let out_m = rt.parity(cfg, RING_HEARTBEAT, out_k, out_m);
    retransmit_rs_stripe(
        sock, rt.epoch, &out_tmpl, stripe_buf, out_k, out_m, now, tx_buf,
    );
    maybe_replenish_twin(
        sock, cfg, rt, &out_tmpl, stripe_buf, out_k, out_m, now, true, tx_buf,
    );

    let chambers_alive = rt.ring0_chambers_alive(rt.now);
    let stars_json = format_stars_json(&hb.stars);
    emit_telemetry(
        sock,
        cfg.tel_addr,
        &format!(
            r#"{{"event":"heartbeat","lap":{},"rtt_ms":{},"dwell_us":{},"photon_duty_pct":{:.4},"ecc_heals":{},"healed_this_lap":{},"kills_survived":{},"stars":{},"star_mask":{},"active_day":{},"star_day1":{},"stars_arr":{stars_json},"chambers_alive":{},"born_ms":{},"ts":{}}}"#,
            hb.total_laps,
            rtt_ms,
            total_dwell,
            duty_pct,
            hb.total_ecc_heals,
            confirmed_heals,
            hb.total_alu_kills_survived,
            hb.star_mask.count_ones(),
            hb.star_mask,
            hb.active_day,
            hb.stars[0],
            chambers_alive,
            hb.born_epoch_ms,
            now
        ),
    );
}

#[allow(clippy::too_many_arguments)]
fn process_workspace_stripe(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    tmpl: &OrbitPacket,
    stripe_buf: &mut [u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    healed: usize,
    tx_buf: &mut [u8; 2048],
) {
    let Some(tag) = WorkspaceTag::read(stripe_buf) else {
        return;
    };
    let total_chunks = tag.total_chunks;
    let flags = u16::from_be_bytes([stripe_buf[8], stripe_buf[9]]);
    let pending_day = stripe_buf[10];
    let pending_val = i64::from_be_bytes(stripe_buf[11..19].try_into().unwrap());
    let now = now_ms();
    let now_i = rt.now;
    let ring = tmpl.ring_id;
    let mut header_regs = [0u8; 16];
    header_regs.copy_from_slice(&stripe_buf[19..35]);
    // A passing header is committed state: the output of step `header_feeds() - 1`.
    let adopt = |rt: &mut AluRuntime| {
        if let Some(feeds) = tag.header_feeds() {
            rt.carry_put(ring, tag.prog, feeds, header_regs, now_i);
        }
    };

    // If this chunk is already carrying a committed star awaiting Ring 0 confirmation,
    // either complete the handoff or drain cleanly once Ring 0 has confirmed it.
    if (flags & 2) != 0 && (1..=25).contains(&pending_day) {
        let confirmed = (rt.last_confirmed_star_mask & (1u32 << (pending_day - 1))) != 0;
        trace_skip(
            sock,
            tmpl,
            if confirmed {
                "star_drain"
            } else {
                "star_handoff"
            },
        );
        if total_chunks > 1 {
            adopt(rt);
        }
        if !confirmed {
            rt.transient_star_handoff =
                Some((pending_day, pending_val, now_i + Duration::from_millis(800)));
            retransmit_rs_stripe(sock, rt.epoch, tmpl, stripe_buf, k, m, now, tx_buf);
        }
        return;
    }

    // Exactly-once register chain across chunks (and across SIGKILLs): step
    // `t = sweep * total_chunks + chunk_idx` runs only with the registers of step `t - 1`, taken from
    // the carry cache, which holds either this process's own last output or a header adopted from a
    // passing chunk. Chunk 0 on sweep 0 starts from the init registers in its own header. Anything
    // else does not run: never guess an input.
    // A mapper can run as soon as its own shards arrive, even when
    // predecessors are parked or lost. Reduction still needs every stripe.
    let carry_regs = if total_chunks > 1 && !tag.mapping() {
        let due = tag.due_step();
        let carry = rt.carry_get(ring, tag.prog);
        if due == 0 {
            None
        } else if let Some(cc) = carry.filter(|cc| cc.feeds == due) {
            Some(cc.regs)
        } else {
            // A step after a finished program (phase >= 254) has nothing left to do: retire.
            let done_before = carry.is_some_and(|cc| cc.regs[0] >= 254 && due >= cc.feeds);
            if header_regs[0] >= 254 || done_before {
                trace_skip(sock, tmpl, "retired");
                return;
            }
            if carry.is_some_and(|cc| cc.feeds > due) {
                // Stale copy: this process already saw the chain pass step `due`, which means a newer
                // version of this chunk went out in full from here (run, or adopted and re-emitted).
                // Only a kill's leftovers (a resurrected twin) look like this; let it go.
                trace_skip(sock, tmpl, "stale");
                return;
            }
            // Not its turn yet (the step before it has not run, or this process has just started
            // and knows nothing): park it on the short loop so it comes back right behind the chunk
            // it waits for, instead of a full lap later and out of order from then on.
            trace_skip(sock, tmpl, "carry_miss");
            adopt(rt);
            park_rs_stripe(sock, rt.epoch, tmpl, stripe_buf, k, m, now, tx_buf);
            return;
        }
    } else {
        None
    };

    let regs_in: Option<[u8; 16]> = if trace::enabled() {
        let mut r = [0u8; 16];
        r.copy_from_slice(carry_regs.as_ref().map_or(&stripe_buf[19..35], |c| &c[..]));
        Some(r)
    } else {
        None
    };

    let Some(step) = execute_workspace_stripe(stripe_buf, carry_regs.as_ref()) else {
        if tag.mapping() {
            eprintln!(
                "[orbit-alu] rejected invalid map pass on ring {ring}, stripe {}",
                tag.chunk_idx
            );
        }
        return;
    };

    if let Some(regs_in) = regs_in {
        let elem_count = u16::from_be_bytes([stripe_buf[4], stripe_buf[5]]) as usize;
        let code_len = u16::from_be_bytes([stripe_buf[6], stripe_buf[7]]) as usize;
        let enc =
            orbit_vm::ElemEncoding::from_flags(u16::from_be_bytes([stripe_buf[8], stripe_buf[9]]))
                .unwrap_or(orbit_vm::ElemEncoding::I64);
        let data_start = orbit_vm::WORKSPACE_HDR_LEN + code_len;
        let mut elems = String::with_capacity(elem_count * 4 + 2);
        elems.push('[');
        for i in 0..elem_count {
            let v = enc.read_at(&stripe_buf[data_start..], i);
            if i > 0 {
                elems.push(',');
            }
            let _ = write!(&mut elems, "{v}");
        }
        elems.push(']');
        let star = step
            .outcome
            .committed_star
            .map_or_else(|| "null".to_string(), |(d, v)| format!("[{d},{v}]"));
        trace::emit(
            sock,
            &format!(
                r#"{{"tr":"exec","ring":{},"stripe":{},"chunk":{},"total_chunks":{},"lap":{},"ep_in":{},"ep":{},"sweep":{},"step":{},"carried":{},"regs_in":"{}","regs_out":"{}","steps":{},"star":{star},"elems_out":{elems},"t":{}}}"#,
                tmpl.ring_id,
                tmpl.stripe_id,
                step.chunk_idx,
                step.total_chunks,
                tmpl.lap,
                tmpl.epoch,
                rt.epoch,
                tag.sweep,
                tag.due_step(),
                carry_regs.is_some(),
                hex16(&regs_in),
                hex16(&step.regs),
                step.outcome.steps,
                trace::now_us()
            ),
        );
    }

    if total_chunks > 1 && tag.feeds_chain() {
        rt.carry_put(ring, tag.prog, tag.due_step() + 1, step.regs, now_i);
    }

    if let Some((day, val)) = step.outcome.committed_star {
        rt.transient_star_handoff = Some((day, val, now_i + Duration::from_millis(800)));
        // stderr goes to the journal (on disk in production): log that a star was committed and
        // where, never its value. The value lives in the heartbeat and the telemetry datagram.
        eprintln!(
            "[orbit-alu] star committed: slot {day} (Day {} Part {}), {} steps, healed={healed}",
            (u32::from(day) + 1) / 2,
            if day % 2 == 1 { 1 } else { 2 },
            step.outcome.steps
        );
        emit_telemetry(
            sock,
            cfg.tel_addr,
            &format!(
                r#"{{"event":"star_committed","day":{day},"answer":{val},"steps":{},"healed":{healed},"reg_hex":"{}","ts":{now}}}"#,
                step.outcome.steps,
                hex16(&step.regs)
            ),
        );
        retransmit_rs_stripe(sock, rt.epoch, tmpl, stripe_buf, k, m, now, tx_buf);
    } else {
        emit_telemetry(
            sock,
            cfg.tel_addr,
            &format!(
                r#"{{"event":"workspace_step","ring_id":{},"chunk":{},"total_chunks":{},"lap":{},"steps":{},"healed":{healed},"reg_hex":"{}","ts":{now}}}"#,
                tmpl.ring_id,
                step.chunk_idx,
                step.total_chunks,
                tmpl.lap + 1,
                step.outcome.steps,
                hex16(&step.regs)
            ),
        );
        if step.regs[0] < 254 {
            retransmit_rs_stripe(sock, rt.epoch, tmpl, stripe_buf, k, m, now, tx_buf);
        }
    }
}

/// Re-emit a stripe on its full itinerary as its next lap.
#[allow(clippy::too_many_arguments)]
fn retransmit_rs_stripe(
    sock: &UdpSocket,
    epoch: u16,
    tmpl: &OrbitPacket,
    stripe_buf: &[u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    now: u64,
    tx_buf: &mut [u8; 2048],
) {
    emit_rs_stripe(sock, epoch, tmpl, stripe_buf, k, m, now, 0, tx_buf);
}

/// Park count at which a waiting chunk gives up the short loop: it keeps this count and travels full
/// laps until it can run. A kill makes a chunk wait at most ~1 lap (4-5 parks); a chunk still waiting
/// after 8 (~2 laps) belongs to a program that lost a stripe, and must not circle Home every 85 ms.
const PARK_GIVE_UP: u8 = 8;

/// Park a workspace stripe whose turn has not come yet: send it unchanged round the short loop
/// (Home -> first reflector -> Home, ~85 ms in the twin) at the same lap with the next park count,
/// instead of a full lap. Waiting chunks thus rejoin right behind the chunk they wait for, which
/// restores chunk order after a late (echo-completed) decode.
#[allow(clippy::too_many_arguments)]
fn park_rs_stripe(
    sock: &UdpSocket,
    epoch: u16,
    tmpl: &OrbitPacket,
    stripe_buf: &[u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    now: u64,
    tx_buf: &mut [u8; 2048],
) {
    let next = tmpl.park.saturating_add(1).min(PARK_GIVE_UP);
    emit_rs_stripe(sock, epoch, tmpl, stripe_buf, k, m, now, next, tx_buf);
}

/// If a dual-chamber ring has lost one chamber for >= `CHAMBER_MISSING_TIMEOUT`, statelessly
/// clone the passing sibling onto the missing chamber and launch it round the short fiber loop
/// (`park = 1`, Home -> first reflector -> Home, ~105 ms physical speed-of-light phase stagger)
/// so it rejoins the global ring out of phase with zero RAM storage and zero dwell.
#[allow(clippy::too_many_arguments)]
fn maybe_replenish_twin(
    sock: &UdpSocket,
    cfg: &AluConfig,
    rt: &mut AluRuntime,
    tmpl: &OrbitPacket,
    stripe_buf: &[u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    now: u64,
    always_dual: bool,
    tx_buf: &mut [u8; 2048],
) {
    let Some(missing_chamber) =
        rt.note_chamber_and_maybe_replenish(tmpl.ring_id, tmpl.stripe_id, rt.now, always_dual)
    else {
        return;
    };
    let mut twin = *tmpl;
    twin.stripe_id = (tmpl.stripe_id & !CHAMBER_BIT) | ((missing_chamber as u32) << 15);
    chamber_route(cfg, &mut twin);
    emit_rs_stripe(sock, rt.epoch, &twin, stripe_buf, k, m, now, 1, tx_buf);
    eprintln!(
        "[orbit-alu] replenished missing Ring {} chamber {} (stripe={}) via short fiber delay loop",
        twin.ring_id, missing_chamber, twin.stripe_id
    );
    emit_telemetry(
        sock,
        cfg.tel_addr,
        &format!(
            r#"{{"event":"chamber_replenished","ring_id":{},"chamber":{},"stripe_id":{},"ts":{now}}}"#,
            twin.ring_id, missing_chamber, twin.stripe_id
        ),
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_rs_stripe(
    sock: &UdpSocket,
    epoch: u16,
    tmpl: &OrbitPacket,
    stripe_buf: &[u8; DEFAULT_STRIPE_LEN],
    k: usize,
    m: usize,
    now: u64,
    park: u8,
    tx_buf: &mut [u8; 2048],
) {
    let k = k.clamp(1, MAX_RS_DATA_SHARDS);
    let m = m.min(MAX_RS_PARITY_SHARDS).min(DEFAULT_TOTAL_SHARDS - k);
    let shard_len = (tmpl.payload_len as usize).clamp(1, MAX_RS_SHARD_LEN);
    let mut padded = [0u8; MAX_RS_SHARD_LEN * MAX_RS_DATA_SHARDS];
    padded[..DEFAULT_STRIPE_LEN].copy_from_slice(stripe_buf);

    let mut p = [[0u8; MAX_RS_SHARD_LEN]; MAX_RS_PARITY_SHARDS];
    let d_slices: [&[u8]; MAX_RS_DATA_SHARDS] = [
        &padded[0..shard_len],
        &padded[shard_len..2 * shard_len],
        &padded[2 * shard_len..3 * shard_len],
        &padded[3 * shard_len..4 * shard_len],
    ];
    let [p0, p1, p2, p3] = &mut p;
    let mut p_slices: [&mut [u8]; MAX_RS_PARITY_SHARDS] = [
        &mut p0[..shard_len],
        &mut p1[..shard_len],
        &mut p2[..shard_len],
        &mut p3[..shard_len],
    ];
    if m > 0 {
        let _ = encode_stripe(&d_slices[..k], &mut p_slices[..m]);
    }

    // Normalize itinerary to Eastbound order before interleaving East/West shards.
    let mut base = *tmpl;
    base.hop_count = base.full_route_len();
    let mut hc = base.hop_count as usize;
    let has_home = hc > 0 && base.hops[0].region_id == 0;
    if base.route_dir == 1 && hc > 2 {
        if has_home {
            base.hops[1..hc].reverse();
        } else {
            base.hops[0..hc].reverse();
        }
        base.route_dir = 0;
    }
    let short = park > 0 && park < PARK_GIVE_UP && has_home && hc >= 2;
    if short {
        // Short loop: every shard to the first reflector and straight back (the rest of the
        // itinerary stays in `hops` for when the stripe rejoins the full ring).
        hc = 2;
        base.hop_count = 2;
    }

    for shard_i in 0..(k + m) {
        let mut out = base;
        if !short {
            out.lap += 1;
        }
        out.park = park;
        out.shard_idx = shard_i as u8;
        out.data_shards = k as u8;
        out.parity_shards = m as u8;
        out.kind = if shard_i < k {
            if tmpl.ring_id == RING_HEARTBEAT {
                PacketKind::Heartbeat
            } else {
                PacketKind::DataShard
            }
        } else {
            PacketKind::ParityShard
        };
        out.total_dwell_us = 0;
        out.lap_start_ms = now;
        out.payload_len = shard_len as u16;
        out.echo = false;
        out.epoch = epoch;

        let src = if shard_i < k {
            d_slices[shard_i]
        } else {
            &p[shard_i - k][..shard_len]
        };
        out.payload[..shard_len].copy_from_slice(src);

        if shard_i % 2 == 1 && hc > 2 {
            out.route_dir = 1;
            if has_home {
                out.hops[1..hc].reverse();
            } else {
                out.hops[0..hc].reverse();
            }
        } else {
            out.route_dir = 0;
        }

        // Awake routes place Home at hop 0 and advance to hop 1; hibernating routes launch to hop 0.
        out.hop_idx = 0;
        let next_hop = if has_home {
            out.advance_hop()
        } else {
            out.current_hop()
        };

        if let Some(hop) = next_hop {
            if trace::enabled() {
                trace::emit(
                    sock,
                    &format!(
                        r#"{{"tr":"tx","node":0,"ring":{},"stripe":{},"shard":{},"lap":{},"park":{},"kind":{},"dir":{},"echo":false,"ep":{},"to":{},"plen":{},"t":{}}}"#,
                        out.ring_id,
                        out.stripe_id,
                        out.shard_idx,
                        out.lap,
                        out.park,
                        out.kind as u8,
                        out.route_dir,
                        out.epoch,
                        hop.region_id,
                        out.payload_len,
                        trace::now_us()
                    ),
                );
            }
            if let Some(len) = out.encode(tx_buf) {
                let dst = SocketAddrV4::new(Ipv4Addr::from(hop.ipv4), hop.port);
                wire_send(sock, &tx_buf[..len], dst);
            }
        }
    }
}

/// Kill safety (RFC-0001 1.1 (b)): called while an arriving shard is still in the kernel queue. Every
/// shard that will be held here before its stripe decodes (arrivals 1..k of an incomplete stripe) is
/// first echoed, so at every instant all `k + m` distinct shards of the stripe are outside this
/// process: on the wire, in the socket queue, or on the short loop. A kill then never takes away
/// erasure margin; only packet loss does.
fn echo_on_arrival(sock: &UdpSocket, rt: &AluRuntime, pkt: &OrbitPacket, tx_buf: &mut [u8; 2048]) {
    // Ring 2 (web) & Ring 3 (guestbook) skip short-loop echoes; k=1 stripes decode immediately
    // on the very first arriving shard with zero ALU accumulation window, so no echo is needed.
    if pkt.parity_shards == 0
        || pkt.data_shards <= 1
        || (pkt.shard_idx as usize) >= DEFAULT_TOTAL_SHARDS
        || matches!(pkt.ring_id, RING_WEB_CONTENT | RING_GUESTBOOK)
    {
        return;
    }
    let k = (pkt.data_shards as usize).clamp(1, MAX_RS_DATA_SHARDS);
    // Echoes are echoed again when they are about to be held here: after a kill the next ALU may
    // itself die before decoding, and the copy must not die with it. A shard is held (and echoed) at
    // most once per process, so this never loops; an echo of this process's own emission with no
    // slot left is a straggler that the handler drops, so it is not echoed either.
    let held = match rt.find_slot(pkt) {
        Some(i) => {
            let slot = &rt.slots[i];
            if slot.completed || slot.received_mask & (1u8 << pkt.shard_idx) != 0 {
                return;
            }
            slot.received_mask.count_ones() as usize
        }
        None if pkt.echo && pkt.epoch == rt.epoch => return,
        None => 0,
    };
    if held < k && !rt.twin_done(pkt) {
        send_echo(sock, pkt, tx_buf);
    }
}

/// Send one copy of a shard held here once round the shortest loop (Home -> the next reflector on
/// its route -> Home). It keeps the original's (ring, stripe, lap, park, epoch, shard) and its full
/// itinerary (only `hop_count` drops to 2), so if this process dies the next ALU can still complete
/// and re-emit the stripe; if not, it arrives after the stripe was decoded and is absorbed.
fn send_echo(sock: &UdpSocket, pkt: &OrbitPacket, tx_buf: &mut [u8; 2048]) {
    let hc = pkt.hop_count as usize;
    if hc < 2 || pkt.hops[0].region_id != 0 {
        return;
    }
    let mut echo = *pkt;
    echo.echo = true;
    echo.hop_count = 2;
    echo.hop_idx = 1;
    let hop = echo.hops[1];
    if trace::enabled() {
        trace::emit(
            sock,
            &format!(
                r#"{{"tr":"echo","node":0,"ring":{},"stripe":{},"shard":{},"lap":{},"park":{},"kind":{},"ep":{},"to":{},"plen":{},"t":{}}}"#,
                echo.ring_id,
                echo.stripe_id,
                echo.shard_idx,
                echo.lap,
                echo.park,
                echo.kind as u8,
                echo.epoch,
                hop.region_id,
                echo.payload_len,
                trace::now_us()
            ),
        );
    }
    if let Some(len) = echo.encode(tx_buf) {
        wire_send(
            sock,
            &tx_buf[..len],
            SocketAddrV4::new(Ipv4Addr::from(hop.ipv4), hop.port),
        );
    }
}

#[cfg(not(test))]
fn wire_send(sock: &UdpSocket, buf: &[u8], dst: SocketAddrV4) {
    let _ = sock.send_to(buf, dst);
}

#[cfg(test)]
thread_local! {
    /// Test hook: number of datagrams this process may still send before it "dies" (None = no limit).
    static SEND_BUDGET: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// Test hook: set when a send was cut off by `SEND_BUDGET`.
    static SEND_BLOCKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn wire_send(sock: &UdpSocket, buf: &[u8], dst: SocketAddrV4) {
    let allowed = SEND_BUDGET.with(|b| match b.get() {
        None => true,
        Some(0) => false,
        Some(n) => {
            b.set(Some(n - 1));
            true
        }
    });
    if allowed {
        let _ = sock.send_to(buf, dst);
    } else {
        SEND_BLOCKED.with(|b| b.set(true));
    }
}

/// Opt-in (`ORBIT_TRACE`) record of a workspace stripe the ALU passed without executing.
fn trace_skip(sock: &UdpSocket, tmpl: &OrbitPacket, reason: &str) {
    if trace::enabled() {
        trace::emit(
            sock,
            &format!(
                r#"{{"tr":"skip","ring":{},"stripe":{},"lap":{},"ep":{},"reason":"{reason}","t":{}}}"#,
                tmpl.ring_id,
                tmpl.stripe_id,
                tmpl.lap,
                tmpl.epoch,
                trace::now_us()
            ),
        );
    }
}

fn emit_telemetry(sock: &UdpSocket, tel_addr: Option<SocketAddrV4>, json: &str) {
    if let Some(addr) = tel_addr {
        let _ = sock.send_to(json.as_bytes(), addr);
    }
}

fn format_stars_json(stars: &[i64; 25]) -> String {
    let mut out = String::with_capacity(96);
    out.push('[');
    for (i, val) in stars.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(&mut out, "{val}");
    }
    out.push(']');
    out
}

fn hex16(bytes: &[u8; 16]) -> String {
    let mut out = String::with_capacity(32);
    for &b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn arg_val(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1).cloned())
}

/// Deterministic kill tests. The ring is simulated in-process: real loopback UDP sockets stand in for
/// the three reflectors (so the ALU's own send path runs unchanged), and a discrete-event queue applies
/// the Digital Twin's leg delays (85/120/110 ms, +2 ms westbound, seeded 0..1 ms jitter). A kill
/// replaces the ALU's whole runtime with a fresh one (new epoch); packets already queued for Home stay
/// queued, as they do in the kernel socket that `orbit-assassin` hands over.
#[cfg(test)]
mod kill_tests {
    use super::*;
    use orbit_lang::compile_source;
    use orbit_proto::DEFAULT_SHARD_LEN;
    use orbit_vm::{execute_chunk, pack_workspace_stripe, WORKSPACE_HDR_LEN};
    use std::cmp::Reverse;
    use std::collections::{BinaryHeap, HashMap, HashSet};

    const LAP_US: u64 = 323_000;
    const WS_RING: u16 = 10;
    const DAY1_P1: &str = include_str!("../../../../puzzles/day1_p1.orb");
    const SAMPLE_X9: &str = include_str!("../../tests/fixtures/day1_sample_x9.txt");
    const SYNTH1200: &str = include_str!("../../tests/fixtures/day1_synth1200.txt");
    const DAY1_SAMPLE: &str = include_str!("../../tests/fixtures/day1_sample.txt");

    /// When (in Home arrivals) to kill, and how many datagrams the dying ALU still gets out.
    #[derive(Clone, Copy, Debug)]
    struct Kill {
        at_arrival: usize,
        /// `None`: die before handling arrival `at_arrival` (it stays queued). `Some(n)`: die after `n`
        /// datagrams sent while handling it. The arrival is peeked, echoed, then consumed: if the echo
        /// is cut off it stays queued for the next ALU; n >= 1 covers decode -> exec -> send.
        sends_before_death: Option<usize>,
    }

    /// A packet the network loses: (ring, stripe, lap, park, shard, echo).
    type PktId = (u16, u32, u64, u8, u8, bool);

    struct Program {
        code: Vec<u8>,
        init_regs: [u8; 16],
        chunks: Vec<Vec<i64>>,
        answer: (u8, i64),
        laps: u64,
    }

    fn program(src: &str, input: &str) -> Program {
        let (img, _) = compile_source(src).unwrap();
        let elems: Vec<i64> = input
            .split_whitespace()
            .map(|t| t.parse().unwrap())
            .collect();
        let cap = ((DEFAULT_STRIPE_LEN - WORKSPACE_HDR_LEN - img.code.len()) / 8).clamp(1, 160);
        let chunks: Vec<Vec<i64>> = elems.chunks(cap).map(|c| c.to_vec()).collect();
        // Reference: `orbit run` semantics, one register file threaded through every chunk in order.
        let mut regs = img.init_regs;
        let mut work = chunks.clone();
        for lap in 1..10_000u64 {
            for (i, c) in work.iter_mut().enumerate() {
                let o = execute_chunk(&img.code, &mut regs, c, i, chunks.len());
                if let Some(star) = o.committed_star {
                    return Program {
                        code: img.code,
                        init_regs: img.init_regs,
                        chunks,
                        answer: star,
                        laps: lap,
                    };
                }
            }
        }
        panic!("reference never finished");
    }

    #[derive(Default, Debug)]
    struct Outcome {
        /// Every distinct star value any ALU incarnation committed or handed off.
        stars: HashSet<(u8, i64)>,
        first_star_us: Option<u64>,
        /// Last time Home re-emitted each (ring, stripe) (non-echo).
        last_tx_us: HashMap<(u16, u32), u64>,
        arrivals: usize,
        echoes: usize,
        kills: usize,
        /// Arrival indices after which some slot held exactly 3 shards (k - 1) of a stripe, and its ring.
        held3_after: Vec<(usize, u16)>,
        /// Decodes: (arrival index, ring, stripe, lap, park) of the version decoded at that arrival.
        decoded_at: Vec<(usize, u16, u32, u64, u8)>,
        /// Packets the simulated network dropped on purpose.
        dropped: usize,
        /// Datagrams Home sent, and of those the parked shards on the short loop.
        home_tx: usize,
        parked_tx: usize,
    }

    struct Sim {
        home: UdpSocket,
        refl: Vec<UdpSocket>,
        route: Vec<RouteHop>,
        queue: BinaryHeap<Reverse<(u64, u64, u8, Vec<u8>)>>,
        seq: u64,
        now_us: u64,
        rng: u64,
        base: Instant,
        cfg: AluConfig,
        rt: AluRuntime,
        epoch: u16,
        tx: [u8; 2048],
        out: Outcome,
        /// Lose these packets on their way to Home, once Home has handled `drop_after` arrivals.
        drops: HashSet<PktId>,
        drop_after: usize,
        home_blackout: std::ops::Range<u64>,
    }

    impl Sim {
        fn new(seed: u64) -> Self {
            let home = UdpSocket::bind("127.0.0.1:0").unwrap();
            let refl: Vec<UdpSocket> = (0..3)
                .map(|_| UdpSocket::bind("127.0.0.1:0").unwrap())
                .collect();
            for r in &refl {
                r.set_nonblocking(true).unwrap();
            }
            let port = |s: &UdpSocket| s.local_addr().unwrap().port();
            let route = vec![
                RouteHop::new([127, 0, 0, 1], port(&home), 0),
                RouteHop::new([127, 0, 0, 1], port(&refl[0]), 1),
                RouteHop::new([127, 0, 0, 1], port(&refl[1]), 2),
                RouteHop::new([127, 0, 0, 1], port(&refl[2]), 3),
            ];
            Self {
                home,
                refl,
                route,
                queue: BinaryHeap::new(),
                seq: 0,
                now_us: 0,
                rng: seed | 1,
                base: Instant::now(),
                cfg: AluConfig {
                    bind_addr: String::new(),
                    socket_from_stdin: false,
                    tel_addr: None,
                    ota_secret: "test".into(),
                    ..AluConfig::default()
                },
                rt: AluRuntime::with_epoch(1),
                epoch: 1,
                tx: [0u8; 2048],
                out: Outcome::default(),
                drops: HashSet::new(),
                drop_after: 0,
                home_blackout: 0..0,
            }
        }

        fn rand(&mut self) -> u64 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            self.rng
        }

        fn push(&mut self, at_us: u64, region: u8, bytes: Vec<u8>) {
            self.seq += 1;
            self.queue.push(Reverse((at_us, self.seq, region, bytes)));
        }

        /// Collect what Home just sent (it lands at the first reflector instantly, as in the twin).
        fn drain(&mut self, arrival: usize) {
            let mut buf = [0u8; 2048];
            for r in 0..3 {
                while let Ok((n, _)) = self.refl[r].recv_from(&mut buf) {
                    let pkt = OrbitPacket::decode(&buf[..n]).unwrap();
                    if arrival != usize::MAX {
                        self.out.home_tx += 1;
                    }
                    if pkt.echo {
                        self.out.echoes += 1;
                    } else {
                        if pkt.park > 0 && pkt.park < PARK_GIVE_UP {
                            self.out.parked_tx += 1;
                        }
                        self.out
                            .last_tx_us
                            .insert((pkt.ring_id, pkt.stripe_id), self.now_us);
                    }
                    self.push(self.now_us, (r + 1) as u8, buf[..n].to_vec());
                }
            }
        }

        fn inject(
            &mut self,
            ring: u16,
            stripe_id: u32,
            stripe: &[u8; DEFAULT_STRIPE_LEN],
            used: usize,
        ) {
            let mut tmpl = OrbitPacket {
                ring_id: ring,
                stripe_id,
                data_shards: 4,
                parity_shards: 2,
                payload_len: used.div_ceil(4).clamp(1, DEFAULT_SHARD_LEN) as u16,
                ..OrbitPacket::default()
            };
            tmpl.set_route(&self.route);
            let mut tx = [0u8; 2048];
            retransmit_rs_stripe(&self.home, 0, &tmpl, stripe, 4, 2, 0, &mut tx);
            self.drain(usize::MAX);
        }

        fn ignite(&mut self) {
            let hb = HeartbeatPayload::default();
            let mut stripe = [0u8; DEFAULT_STRIPE_LEN];
            let len = hb.encode(&mut stripe);
            self.inject(RING_HEARTBEAT, 0, &stripe, len);
            self.now_us += 150_000;
            self.inject(RING_HEARTBEAT, CHAMBER_BIT, &stripe, len);
        }

        fn inject_program(&mut self, p: &Program) {
            for (i, c) in p.chunks.iter().enumerate() {
                let mut stripe = [0u8; DEFAULT_STRIPE_LEN];
                pack_workspace_stripe(
                    &mut stripe,
                    i as u16,
                    p.chunks.len() as u16,
                    &p.init_regs,
                    &p.code,
                    c,
                    None,
                    0x5EED,
                );
                self.inject(WS_RING, i as u32, &stripe, DEFAULT_STRIPE_LEN);
                self.now_us += 25_000;
            }
        }

        fn kill(&mut self) {
            self.epoch += 1;
            self.rt = AluRuntime::with_epoch(self.epoch);
            self.out.kills += 1;
        }

        fn run_until(&mut self, end_us: u64, kills: &[Kill]) {
            while let Some(Reverse((t, _, region, bytes))) = self.queue.pop() {
                if t > end_us {
                    self.queue.push(Reverse((t, 0, region, bytes)));
                    break;
                }
                self.now_us = t;
                let mut pkt = OrbitPacket::decode(&bytes).unwrap();
                if region != 0 {
                    // Reflector: forward along the source route after its leg delay.
                    let Some(next) = pkt.advance_hop() else {
                        continue;
                    };
                    let mut us = [0, 85_000, 120_000, 110_000][region as usize];
                    if pkt.route_dir == 1 {
                        us += 2_000;
                    }
                    us += self.rand() % 1_001;
                    let mut buf = [0u8; 2048];
                    let n = pkt.encode(&mut buf).unwrap();
                    self.push(t + us, next.region_id, buf[..n].to_vec());
                    continue;
                }
                if self.home_blackout.contains(&t) {
                    self.out.dropped += 1;
                    continue;
                }
                let id: PktId = (
                    pkt.ring_id,
                    pkt.stripe_id,
                    pkt.lap,
                    pkt.park,
                    pkt.shard_idx,
                    pkt.echo,
                );
                if self.out.arrivals > self.drop_after && self.drops.contains(&id) {
                    self.out.dropped += 1;
                    continue;
                }
                let idx = self.out.arrivals;
                self.out.arrivals += 1;
                let mut budget = None;
                for k in kills.iter().filter(|k| k.at_arrival == idx) {
                    match k.sends_before_death {
                        None => self.kill(),
                        Some(n) => budget = Some(n),
                    }
                }
                SEND_BUDGET.with(|b| b.set(budget));
                SEND_BLOCKED.with(|b| b.set(false));
                let now = self.base + Duration::from_micros(t);
                self.rt.expire_transient_state(now);
                // Peek phase, as in `main`: echo while the datagram is still in the socket queue.
                echo_on_arrival(&self.home, &self.rt, &pkt, &mut self.tx);
                if SEND_BLOCKED.with(|b| b.get()) {
                    // Died before consuming it: the datagram waits in the handed-over socket.
                    SEND_BUDGET.with(|b| b.set(None));
                    self.drain(idx);
                    self.push(t, 0, bytes);
                    self.kill();
                    continue;
                }
                let was_done = self.rt.find_slot(&pkt).map(|i| self.rt.slots[i].completed);
                handle_stripe_shard(&self.home, &self.cfg, &mut self.rt, &pkt, now, &mut self.tx);
                SEND_BUDGET.with(|b| b.set(None));
                let done = self
                    .rt
                    .find_slot(&pkt)
                    .is_some_and(|i| self.rt.slots[i].completed);
                if done && was_done != Some(true) {
                    self.out
                        .decoded_at
                        .push((idx, pkt.ring_id, pkt.stripe_id, pkt.lap, pkt.park));
                }
                if let Some((day, val, _)) = self.rt.transient_star_handoff {
                    self.out.stars.insert((day, val));
                    self.out.first_star_us.get_or_insert(t);
                }
                if let Some(s) = self
                    .rt
                    .slots
                    .iter()
                    .find(|s| s.active && !s.completed && s.received_mask.count_ones() == 3)
                {
                    self.out.held3_after.push((idx, s.ring_id));
                }
                self.drain(idx);
                if budget.is_some() {
                    self.kill();
                }
            }
        }
    }

    #[test]
    fn home_blackout_sweep() {
        // Sweep the start phase over ~two ordinary laps, with seeded leg jitter.
        for ms in [100, 340, 500, 1000] {
            let mut live = [0; 2];
            for (mode, count) in live.iter_mut().enumerate() {
                for phase in 0..16 {
                    let mut sim = Sim::new(123);
                    sim.cfg.compact_wire = true;
                    sim.cfg.ring0_rs = Some((1, 2));
                    sim.cfg.resilient = mode == 1;
                    let start = 2_000_000 + phase * 40_000;
                    let end = start + ms * 1000;
                    sim.home_blackout = start..end;
                    sim.ignite();
                    sim.run_until(end + 1_500_000, &[]);
                    if sim.out.last_tx_us.values().any(|&t| t > end + 700_000) {
                        *count += 1;
                    }
                }
            }
            eprintln!(
                "Home blackout {ms} ms, surviving phases / 16: normal {}, resilient {}",
                live[0], live[1]
            );
            match ms {
                100 => assert_eq!(live, [16, 16]),
                340 | 500 => assert!(live[0] == 0 && live[1] > 0),
                1000 => assert_eq!(live, [0, 0]),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn provider_failover_normalizes_the_returning_route() {
        let a = "127.0.0.1:9101,127.0.0.1:9102,127.0.0.1:9103";
        let b = "127.0.0.1:9201,127.0.0.1:9202,127.0.0.1:9203";
        assert!(provider_routes(a, a).is_none());
        let cfg = AluConfig {
            resilient: true,
            compact_wire: true,
            providers: Some(provider_routes(a, b).unwrap()),
            ..AluConfig::default()
        };
        let mut p = OrbitPacket {
            stripe_id: CHAMBER_BIT,
            compact: true,
            ..OrbitPacket::default()
        };
        p.set_route(
            &[9000, 9101, 9102, 9103]
                .map(|port| RouteHop::new([127, 0, 0, 1], port, (port % 100) as u8)),
        );
        chamber_route(&cfg, &mut p);
        assert!(!p.compact);
        assert_eq!(p.hop_count, 7);
        assert_eq!(p.hops[1].port, 9201);
        assert_eq!(&p.hops[1..4], &p.hops[4..7]);
        let east = p;
        p.hops[1..7].reverse();
        p.route_dir = 1;
        chamber_route(&cfg, &mut p);
        assert_eq!(p, east);
        p.stripe_id = 0;
        chamber_route(&cfg, &mut p);
        p.park = 1;
        assert_eq!(p.full_route_len(), 4);
        assert_eq!(p.hops[1].port, 9101);
    }

    #[test]
    fn parity_boost_requires_confirmed_loss_and_decays() {
        let mut rt = AluRuntime::with_epoch(1);
        let cfg = AluConfig {
            resilient: true,
            ..AluConfig::default()
        };
        for (lap, mask) in [(1, 0b111), (2, 0b101)] {
            let now = rt.now;
            let pkt = OrbitPacket {
                data_shards: 1,
                parity_shards: 2,
                lap,
                ..OrbitPacket::default()
            };
            let i = rt.find_or_allocate_slot(&pkt, now);
            rt.slots[i].completed = true;
            rt.slots[i].received_mask = mask;
            rt.expire_transient_state(now + COMPLETED_STRIPE_TIMEOUT);
            assert_eq!(rt.parity(&cfg, 0, 1, 2), 2);
            rt.expire_transient_state(now + COMPLETED_STRIPE_TIMEOUT + Duration::from_millis(1));
            assert_eq!(rt.parity(&cfg, 0, 1, 2), if lap == 1 { 2 } else { 3 });
        }
        assert_eq!(rt.parity(&cfg, 0, 1, 4), 4);
        assert_eq!(rt.parity(&cfg, 2, 4, 1), 1);
        rt.expire_transient_state(rt.now + PARITY_HOLD);
        assert_eq!(rt.parity(&cfg, 0, 1, 2), 2);
    }

    #[test]
    fn independent_maps_reduce_in_order_after_restart() {
        let (img, _) =
            compile_source(include_str!("../../../../examples/parallel_trees.orb")).unwrap();
        let mut sim = Sim::new(42);
        for i in (0..3).rev() {
            let mut stripe = [0; DEFAULT_STRIPE_LEN];
            let used = orbit_vm::pack_workspace_stripe_typed(
                &mut stripe,
                i,
                3,
                &img.init_regs,
                &img.code,
                &vec![35; 1 + i as usize * 150],
                None,
                77,
                orbit_vm::ElemEncoding::U8,
            );
            stripe[8] = 1;
            sim.inject(WS_RING, i as u32, &stripe, used);
            sim.now_us += 25_000;
        }
        sim.run_until(420_000, &[]);
        assert_eq!(sim.out.parked_tx, 0);
        assert_eq!(sim.out.last_tx_us.len(), 3);
        assert!(sim.out.stars.is_empty());
        sim.kill();
        sim.run_until(10 * LAP_US, &[]);
        assert_eq!(sim.out.stars, HashSet::from([(1, 453)]));
    }

    /// Ignite, inject `p`, run long enough for the answer plus a few laps; return the outcome.
    fn run(p: &Program, kills: &[Kill], seed: u64) -> Outcome {
        run_with_drops(p, kills, seed, &HashSet::new(), 0)
    }

    fn run_with_drops(
        p: &Program,
        kills: &[Kill],
        seed: u64,
        drops: &HashSet<PktId>,
        drop_after: usize,
    ) -> Outcome {
        // The runtime's fixed slot table is ~1 MB; give each simulated ring a roomy stack.
        std::thread::scope(|s| {
            std::thread::Builder::new()
                .stack_size(64 << 20)
                .spawn_scoped(s, || {
                    let mut sim = Sim::new(seed);
                    sim.drops = drops.clone();
                    sim.drop_after = drop_after;
                    sim.ignite();
                    sim.inject_program(p);
                    let budget_laps = p.laps + 6 + 2 * kills.len() as u64;
                    sim.run_until(sim.now_us + budget_laps * LAP_US, kills);
                    sim.out
                })
                .unwrap()
                .join()
                .unwrap()
        })
    }

    fn assert_safe(p: &Program, o: &Outcome, what: &str) {
        assert!(
            o.stars.iter().all(|s| *s == p.answer),
            "{what}: wrong answer {:?} (expected {:?})",
            o.stars,
            p.answer
        );
        assert!(
            o.stars.contains(&p.answer),
            "{what}: no answer (stripe lost?) {o:?}"
        );
        let end = o.last_tx_us.values().copied().max().unwrap_or(0);
        for chamber in [0u32, CHAMBER_BIT] {
            let last = o
                .last_tx_us
                .get(&(RING_HEARTBEAT, chamber))
                .copied()
                .unwrap_or(0);
            assert!(
                end.saturating_sub(last) < 2 * LAP_US,
                "{what}: heartbeat chamber {chamber} lost (last seen {last} us, end {end} us)"
            );
        }
    }

    fn sweep(p: &Program, stride: usize, seed: u64) -> usize {
        let clean = run(p, &[], seed);
        assert_safe(p, &clean, "no kill");
        let n = clean.arrivals;
        let mut checked = 0;
        for at in (0..n).step_by(stride) {
            let o = run(
                p,
                &[Kill {
                    at_arrival: at,
                    sends_before_death: None,
                }],
                seed,
            );
            assert_safe(p, &o, &format!("kill before arrival {at}"));
            checked += 1;
        }
        eprintln!("kill sweep: {checked} kill points over {n} Home arrivals (stride {stride})");
        checked
    }

    fn x9() -> Program {
        program(DAY1_P1, SAMPLE_X9)
    }

    /// Made-up 2,000-number input: 13 stripes, a full ring like the real Day 1 input.
    fn synth13() -> Program {
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let input: Vec<String> = (0..2000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (100 + x % 60).to_string()
            })
            .collect();
        program(DAY1_P1, &input.join("\n"))
    }

    #[test]
    fn no_kill_matches_reference_laps() {
        for (p, name) in [
            (program(DAY1_P1, DAY1_SAMPLE), "1 stripe"),
            (x9(), "2 stripes"),
        ] {
            let o = run(&p, &[], 7);
            assert_safe(&p, &o, name);
            // Injected at ~150 ms; the star arrives on lap `laps` (first pass = lap 1).
            let lap_of_star = o.first_star_us.unwrap() / LAP_US;
            assert!(
                lap_of_star <= p.laps + 1,
                "{name}: star on lap {lap_of_star}, reference {}",
                p.laps
            );
        }
    }

    /// Cause 1: a kill after the last chunk ran and before chunk 0's next pass. The old ALU then ran
    /// chunk 0 from its own lap-old header and counted its batch twice (1,409,967 instead of 1,301,508
    /// for this input).
    #[test]
    fn kill_between_last_chunk_and_chunk0_is_exactly_once() {
        let p = x9();
        assert_eq!(p.chunks.len(), 2);
        let clean = run(&p, &[], 11);
        let last = (p.chunks.len() - 1) as u32;
        let points: Vec<usize> = clean
            .decoded_at
            .iter()
            .filter(|d| d.1 == WS_RING && d.2 == last)
            .map(|d| d.0 + 1)
            .collect();
        assert!(points.len() >= 2, "{points:?}");
        for at in points {
            let o = run(
                &p,
                &[Kill {
                    at_arrival: at,
                    sends_before_death: None,
                }],
                11,
            );
            assert_safe(&p, &o, &format!("kill after last chunk (arrival {at})"));
        }
    }

    /// Cause 2: a kill while Home holds 3 of a stripe's 6 shards (eastbound in, westbound not yet).
    #[test]
    fn kill_while_holding_three_shards_loses_nothing() {
        let p = x9();
        let clean = run(&p, &[], 13);
        assert!(!clean.held3_after.is_empty());
        for &(at, _) in clean.held3_after.iter().step_by(3) {
            let o = run(
                &p,
                &[Kill {
                    at_arrival: at + 1,
                    sends_before_death: None,
                }],
                13,
            );
            assert_safe(
                &p,
                &o,
                &format!("kill holding 3 shards (after arrival {at})"),
            );
        }
    }

    /// The decode -> exec -> send window: die after only `n` of the new shards went out.
    #[test]
    fn kill_mid_send_loses_nothing_and_never_forks() {
        let p = x9();
        let clean = run(&p, &[], 17);
        let decodes: Vec<usize> = clean
            .decoded_at
            .iter()
            .filter(|d| d.1 == WS_RING || d.1 == RING_HEARTBEAT)
            .map(|d| d.0)
            .collect();
        for &at in decodes.iter().step_by(2) {
            for n in 0..=7 {
                let o = run(
                    &p,
                    &[Kill {
                        at_arrival: at,
                        sends_before_death: Some(n),
                    }],
                    17,
                );
                assert_safe(&p, &o, &format!("die after {n} sends at arrival {at}"));
            }
        }
    }

    #[test]
    fn kill_at_every_arrival_two_stripes() {
        let stride = if cfg!(debug_assertions) { 5 } else { 1 };
        assert!(sweep(&x9(), stride, 19) > 50);
    }

    #[test]
    fn kill_at_every_arrival_eight_stripes() {
        let p = program(DAY1_P1, SYNTH1200);
        assert_eq!(p.chunks.len(), 8);
        let stride = if cfg!(debug_assertions) { 29 } else { 1 };
        assert!(sweep(&p, stride, 23) > 20);
    }

    #[test]
    fn kill_storm_every_lap() {
        // One kill per ~half lap at pseudo-random phases (several kills in one run).
        let p = program(DAY1_P1, SYNTH1200);
        for seed in 1..=4u64 {
            let mut kills = Vec::new();
            let mut at = 5 + seed as usize;
            while at < 3000 {
                kills.push(Kill {
                    at_arrival: at,
                    sends_before_death: None,
                });
                at += 37 + (seed as usize * 13) % 23;
            }
            let o = run(&p, &kills, seed);
            assert_safe(&p, &o, &format!("storm seed {seed} ({} kills)", o.kills));
        }
    }

    /// Round 2, order: a kill while Home holds 3 shards of a chunk makes the next ALU finish that chunk
    /// from echoes ~85 ms late, behind 1-3 later chunks. Without parking every such inversion cost a lap
    /// per sweep for the rest of the run (real input: 79-207 laps instead of 77). With parking the
    /// waiting chunks come back right behind it. What a kill still costs: the dead ALU's carry, so the
    /// late chunk may wait for its predecessor's next pass (~1 lap), plus a short loop or two.
    #[test]
    fn kill_reorder_is_repaired_within_a_lap_and_a_half() {
        let p = synth13();
        assert_eq!(p.chunks.len(), 13);
        let clean = run(&p, &[], 29);
        assert_safe(&p, &clean, "no kill");
        assert_eq!(clean.parked_tx, 0, "no-kill run must never park");
        let t_clean = clean.first_star_us.unwrap();
        let points: Vec<usize> = clean
            .held3_after
            .iter()
            .filter(|(_, ring)| *ring == WS_RING)
            .map(|(at, _)| *at)
            .collect();
        let stride = if cfg!(debug_assertions) { 40 } else { 4 };
        let mut worst = 0u64;
        let mut checked = 0;
        for &at in points.iter().step_by(stride) {
            let o = run(
                &p,
                &[Kill {
                    at_arrival: at + 1,
                    sends_before_death: None,
                }],
                29,
            );
            assert_safe(
                &p,
                &o,
                &format!("13 stripes, kill holding 3 shards (after arrival {at})"),
            );
            let late = o.first_star_us.unwrap().saturating_sub(t_clean);
            worst = worst.max(late);
            assert!(
                late <= LAP_US * 3 / 2,
                "kill after arrival {at}: answer {late} us late (> 1.5 laps); chunk order not repaired"
            );
            checked += 1;
        }
        eprintln!(
            "reorder: {checked} kills at 3 held shards, 13 stripes, {} laps clean; worst delay {} ms",
            p.laps,
            worst / 1000
        );
    }

    /// Round 2, loss + kill: die right after the k-th shard arrived (its echo out or not), and lose any
    /// two of the stripe's other copies still on their way (echoes or originals). All six shard
    /// indices were outside the process, so two losses are within the 4+2 budget.
    #[test]
    fn kill_at_decode_plus_two_lost_copies_loses_nothing() {
        let p = x9();
        let clean = run(&p, &[], 31);
        let decodes: Vec<(usize, u16, u32, u64, u8)> = clean
            .decoded_at
            .iter()
            .copied()
            .filter(|d| d.1 == WS_RING || d.1 == RING_HEARTBEAT)
            .collect();
        let stride = if cfg!(debug_assertions) { 25 } else { 3 };
        let mut runs = 0;
        for &(at, ring, stripe, lap, park) in decodes.iter().step_by(stride) {
            let ids: Vec<PktId> = (0..6u8)
                .flat_map(|sh| {
                    [
                        (ring, stripe, lap, park, sh, false),
                        (ring, stripe, lap, park, sh, true),
                    ]
                })
                .collect();
            for a in 0..ids.len() {
                for b in a + 1..ids.len() {
                    let drops: HashSet<PktId> = [ids[a], ids[b]].into_iter().collect();
                    for n in [0, 1] {
                        let kill = Kill {
                            at_arrival: at,
                            sends_before_death: Some(n),
                        };
                        let o = run_with_drops(&p, &[kill], 31, &drops, at);
                        assert_safe(
                            &p,
                            &o,
                            &format!("die after {n} sends at decode {at} ({ring}/{stripe} lap {lap}), lost {drops:?}"),
                        );
                        runs += 1;
                    }
                }
            }
        }
        eprintln!("loss+kill: {runs} runs (kill at decode, 2 of 12 copies lost)");
    }

    /// Round 2, cost after a pure-loss stripe: the program is dead, and its other chunks wait forever.
    /// They may park ~2 laps, then must go back to full laps (a lap per pass, as before parking).
    #[test]
    fn chunks_of_a_dead_program_stop_parking() {
        let p = synth13();
        let drops: HashSet<PktId> = (0..6u8).map(|sh| (WS_RING, 5, 2, 0, sh, false)).collect();
        let o = run_with_drops(&p, &[], 37, &drops, 0);
        assert!(o.stars.is_empty(), "chunk 5 was lost; there is no answer");
        assert_eq!(o.dropped, 6);
        // 12 waiting chunks x 6 shards x at most 7 short-loop passes each.
        assert!(
            o.parked_tx <= 12 * 6 * 7,
            "{} parked shards: dead program keeps circling Home",
            o.parked_tx
        );
        eprintln!(
            "dead program: {} parked shards, {} Home datagrams",
            o.parked_tx, o.home_tx
        );
    }

    /// 2+4 RS on Ring 0 survives dropping 4 of 6 shards (entire Eastbound direction + 1 Westbound shard).
    #[test]
    fn ring0_2_plus_4_survives_four_dropped_shards() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let recv_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        recv_sock.set_nonblocking(true).unwrap();
        let dst = match recv_sock.local_addr().unwrap() {
            std::net::SocketAddr::V4(v) => v,
            _ => unreachable!(),
        };
        let cfg = AluConfig {
            bind_addr: "127.0.0.1:0".into(),
            socket_from_stdin: false,
            tel_addr: None,
            ota_secret: "test".into(),
            ..AluConfig::default()
        };
        let mut rt = AluRuntime::with_epoch(7);
        let hb = HeartbeatPayload {
            total_laps: 42,
            star_mask: 3,
            stars: {
                let mut s = [0i64; 25];
                s[0] = 126_865_256;
                s[1] = 22_929_900;
                s
            },
            ..HeartbeatPayload::default()
        };
        let mut stripe = [0u8; DEFAULT_STRIPE_LEN];
        let hb_len = hb.encode(&mut stripe);
        let shard_len = hb_len.div_ceil(2);
        let mut p = [[0u8; MAX_RS_SHARD_LEN]; 4];
        let d_slices: [&[u8]; 2] = [&stripe[0..shard_len], &stripe[shard_len..2 * shard_len]];
        let [p0, p1, p2, p3] = &mut p;
        let mut p_slices: [&mut [u8]; 4] = [
            &mut p0[..shard_len],
            &mut p1[..shard_len],
            &mut p2[..shard_len],
            &mut p3[..shard_len],
        ];
        encode_stripe(&d_slices, &mut p_slices).unwrap();

        let mut route = [
            RouteHop::new([127, 0, 0, 1], dst.port(), 0),
            RouteHop::new([127, 0, 0, 1], dst.port(), 1),
            RouteHop::new([127, 0, 0, 1], dst.port(), 2),
            RouteHop::new([127, 0, 0, 1], dst.port(), 3),
        ];
        // Verify rolling-OTA gate: while any reflector is still v1/v2, stay ORB0 (never break old reflectors).
        let mut v1_pkt = OrbitPacket::default();
        v1_pkt.set_route(&route);
        assert!(!reflectors_support_orb2(&v1_pkt));
        for h in &mut route[1..] {
            h.ota_version = 3;
        }
        v1_pkt.set_route(&route);
        assert!(reflectors_support_orb2(&v1_pkt));
        let mut tx_buf = [0u8; 2048];
        let now = Instant::now();
        // Drop shards {0, 2, 4} (entire Eastbound!) AND shard {1} (Westbound): only {3, 5} arrive!
        for shard_i in [3usize, 5usize] {
            let mut pkt = OrbitPacket {
                ring_id: RING_HEARTBEAT,
                kind: PacketKind::ParityShard,
                stripe_id: 0,
                shard_idx: shard_i as u8,
                data_shards: 2,
                parity_shards: 4,
                lap: 42,
                epoch: 7,
                payload_len: shard_len as u16,
                ..OrbitPacket::default()
            };
            pkt.payload[..shard_len].copy_from_slice(&p[shard_i - 2][..shard_len]);
            pkt.set_route(&route);
            let done = handle_stripe_shard(&sock, &cfg, &mut rt, &pkt, now, &mut tx_buf);
            if shard_i == 5 {
                assert!(
                    done,
                    "2+4 RS must reconstruct Ring 0 from just 2 surviving parity shards"
                );
            }
        }
        // Verify 6 retransmitted shards (lap 43, k=2, m=4) with both stars intact.
        let mut count = 0;
        let mut rx = [0u8; 2048];
        while let Ok((n, _)) = recv_sock.recv_from(&mut rx) {
            let pkt = OrbitPacket::decode(&rx[..n]).unwrap();
            assert_eq!(pkt.lap, 43);
            assert_eq!((pkt.data_shards, pkt.parity_shards), (2, 4));
            count += 1;
        }
        assert_eq!(count, 6);
    }

    /// 3+3 RS on Ring 2/3 survives losing an entire Eastbound direction (all 3 shards {0,2,4} dropped).
    #[test]
    fn ring2_3_plus_3_survives_full_direction_blackout() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let recv_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        recv_sock.set_nonblocking(true).unwrap();
        let dst = match recv_sock.local_addr().unwrap() {
            std::net::SocketAddr::V4(v) => v,
            _ => unreachable!(),
        };
        let cfg = AluConfig {
            bind_addr: "127.0.0.1:0".into(),
            socket_from_stdin: false,
            tel_addr: None,
            ota_secret: "test".into(),
            ..AluConfig::default()
        };
        let mut rt = AluRuntime::with_epoch(9);
        let mut chunk = WebAssetChunk {
            asset_id: ASSET_INDEX_HTML,
            chunk_idx: 0,
            total_chunks: 1,
            encoding: 0,
            data_len: 1800,
            total_len: 1800,
            visitor_hits: 77,
            data: [0x5A; WEB_CHUNK_MAX_DATA],
        };
        chunk.data[0..5].copy_from_slice(b"ORBIT");
        let mut stripe = [0u8; DEFAULT_STRIPE_LEN];
        let used = chunk.encode(&mut stripe).unwrap();
        let shard_len = used.div_ceil(3);
        assert!(shard_len <= MAX_RS_SHARD_LEN);

        let mut padded = [0u8; MAX_RS_SHARD_LEN * 3];
        padded[..DEFAULT_STRIPE_LEN].copy_from_slice(&stripe);
        let d_slices: [&[u8]; 3] = [
            &padded[0..shard_len],
            &padded[shard_len..2 * shard_len],
            &padded[2 * shard_len..3 * shard_len],
        ];
        let mut p = [[0u8; MAX_RS_SHARD_LEN]; 3];
        let [p0, p1, p2] = &mut p;
        let mut p_slices: [&mut [u8]; 3] = [
            &mut p0[..shard_len],
            &mut p1[..shard_len],
            &mut p2[..shard_len],
        ];
        encode_stripe(&d_slices, &mut p_slices).unwrap();

        let mut route = [
            RouteHop::new([127, 0, 0, 1], dst.port(), 0),
            RouteHop::new([127, 0, 0, 1], dst.port(), 1),
            RouteHop::new([127, 0, 0, 1], dst.port(), 2),
            RouteHop::new([127, 0, 0, 1], dst.port(), 3),
        ];
        // Verify rolling-OTA gate: while any reflector is still v1/v2, stay ORB0 (never break old reflectors).
        let mut v1_pkt = OrbitPacket::default();
        v1_pkt.set_route(&route);
        assert!(!reflectors_support_orb2(&v1_pkt));
        for h in &mut route[1..] {
            h.ota_version = 3;
        }
        v1_pkt.set_route(&route);
        assert!(reflectors_support_orb2(&v1_pkt));
        let mut tx_buf = [0u8; 2048];
        let now = Instant::now();
        // Drop ALL Eastbound shards {0, 2, 4}; only Westbound {1, 3, 5} arrive!
        for shard_i in [1usize, 3usize, 5usize] {
            let mut pkt = OrbitPacket {
                ring_id: RING_WEB_CONTENT,
                kind: if shard_i < 3 {
                    PacketKind::DataShard
                } else {
                    PacketKind::ParityShard
                },
                stripe_id: 0,
                shard_idx: shard_i as u8,
                data_shards: 3,
                parity_shards: 3,
                lap: 10,
                epoch: 9,
                payload_len: shard_len as u16,
                ..OrbitPacket::default()
            };
            let src = if shard_i < 3 {
                d_slices[shard_i]
            } else {
                &p[shard_i - 3][..shard_len]
            };
            pkt.payload[..shard_len].copy_from_slice(src);
            pkt.set_route(&route);
            handle_stripe_shard(&sock, &cfg, &mut rt, &pkt, now, &mut tx_buf);
        }

        let mut count = 0;
        let mut rx = [0u8; 2048];
        while let Ok((n, _)) = recv_sock.recv_from(&mut rx) {
            let pkt = OrbitPacket::decode(&rx[..n]).unwrap();
            assert_eq!(pkt.lap, 11);
            assert_eq!((pkt.data_shards, pkt.parity_shards), (3, 3));
            count += 1;
        }
        assert_eq!(
            count, 6,
            "3+3 RS must reconstruct and re-emit all 6 shards after full Eastbound loss"
        );
    }

    /// When Ring 0 Chamber B dies, Chamber A statelessly clones Chamber B round the short fiber loop
    /// after `CHAMBER_MISSING_TIMEOUT` with zero RAM persistence.
    #[test]
    fn stateless_twin_replenishment_heals_missing_chamber() {
        let mut rt = AluRuntime::with_epoch(11);
        let t0 = Instant::now();
        // Both chambers alive initially: no replenishment.
        assert_eq!(
            rt.note_chamber_and_maybe_replenish(RING_HEARTBEAT, 0, t0, true),
            None
        );
        assert_eq!(
            rt.note_chamber_and_maybe_replenish(RING_HEARTBEAT, CHAMBER_BIT, t0, true),
            None
        );
        assert_eq!(rt.ring0_chambers_alive(t0), 2);

        // Chamber B disappears for 5s while Chamber A keeps orbiting -> triggers replenish of Chamber 1!
        let t5 = t0 + Duration::from_secs(5);
        assert_eq!(
            rt.note_chamber_and_maybe_replenish(RING_HEARTBEAT, 0, t5, true),
            Some(1)
        );
        assert_eq!(rt.ring0_chambers_alive(t5), 1);

        // Cooldown prevents double-spawning on the very next lap (350ms later).
        let t5_35 = t5 + Duration::from_millis(350);
        assert_eq!(
            rt.note_chamber_and_maybe_replenish(RING_HEARTBEAT, 0, t5_35, true),
            None
        );
    }

    /// A full 140x140 ASCII grid (19,600 u8 bytes) packs into <= 15 stripes and survives SIGKILL
    /// through the planetary simulator with zero RAM persistence.
    #[test]
    fn packed_u8_140x140_grid_runs_under_15_stripes_with_kills() {
        let src = r#"
            @reg reg phase: u8 = 0
            @reg reg hashes: u32 = 0
            @ocean ring grid: [u8; 19600]

            pass COUNT_HASHES when @reg.phase == 0 {
                let i = 0;
                let c = 0;
                while i < pkt.len {
                    if pkt[i] == 35 {
                        c += 1;
                    }
                    i += 1;
                }
                @reg.hashes += c;
                if pkt.is_last {
                    @reg.phase = 255;
                    commit_star(9, @reg.hashes);
                }
            }
        "#;
        let (img, rep) = compile_source(src).unwrap();
        let enc = orbit_vm::ElemEncoding::from_scalar(rep.primary_elem_type());
        assert_eq!(enc, orbit_vm::ElemEncoding::U8);

        let cap = orbit_vm::max_elems_per_stripe(img.code.len(), enc);
        let grid: Vec<i64> = (0..19_600usize)
            .map(|idx| {
                if idx % 7 == 0 {
                    b'#' as i64
                } else {
                    b'.' as i64
                }
            })
            .collect();
        let expected_hashes = grid.iter().filter(|&&b| b == b'#' as i64).count() as i64;
        let chunks: Vec<Vec<i64>> = grid.chunks(cap).map(|c| c.to_vec()).collect();
        assert!(
            chunks.len() <= 15,
            "140x140 u8 grid should fit in <= 15 stripes, got {}",
            chunks.len()
        );

        let mut sim = Sim::new(4242);
        sim.ignite();
        for (i, c) in chunks.iter().enumerate() {
            let mut stripe = [0u8; DEFAULT_STRIPE_LEN];
            let used = orbit_vm::pack_workspace_stripe_typed(
                &mut stripe,
                i as u16,
                chunks.len() as u16,
                &img.init_regs,
                &img.code,
                c,
                None,
                0xA0C2,
                enc,
            );
            sim.inject(WS_RING, i as u32, &stripe, used);
            sim.now_us += 25_000;
        }
        // Kill the ALU mid-sweep!
        let kills = [Kill {
            at_arrival: 30,
            sends_before_death: Some(2),
        }];
        sim.run_until(sim.now_us + 8 * LAP_US, &kills);
        assert_eq!(sim.out.stars, HashSet::from([(9u8, expected_hashes)]));
    }

    /// Enabling compact mode (`ORB2` + `HBK1` + `GBK1` + in-flight RS retune) shrinks live
    /// legacy `ORB0` Ring 0 (236 B, 2+4) and Ring 3 (1,040 B, 2+2) waves in mid-air with zero
    /// data loss and >70% fewer UDP wire bytes per lap.
    #[test]
    fn compact_mode_shrinks_ring0_and_ring3_in_flight() {
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let recv_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        recv_sock.set_nonblocking(true).unwrap();
        let dst = match recv_sock.local_addr().unwrap() {
            std::net::SocketAddr::V4(v) => v,
            _ => unreachable!(),
        };
        let cfg = AluConfig {
            bind_addr: "127.0.0.1:0".into(),
            ota_secret: "test".into(),
            compact_wire: true,
            ring0_rs: Some((1, 2)),
            ring3_rs: Some((1, 1)),
            ring3_single_chamber: false,
            ..AluConfig::default()
        };
        let mut rt = AluRuntime::with_epoch(11);
        let mut route = [
            RouteHop::new([127, 0, 0, 1], dst.port(), 0),
            RouteHop::new([127, 0, 0, 1], dst.port(), 1),
            RouteHop::new([127, 0, 0, 1], dst.port(), 2),
            RouteHop::new([127, 0, 0, 1], dst.port(), 3),
        ];
        // Verify rolling-OTA gate: while any reflector is still v1/v2, stay ORB0 (never break old reflectors).
        let mut v1_pkt = OrbitPacket::default();
        v1_pkt.set_route(&route);
        assert!(!reflectors_support_orb2(&v1_pkt));
        for h in &mut route[1..] {
            h.ota_version = 3;
        }
        v1_pkt.set_route(&route);
        assert!(reflectors_support_orb2(&v1_pkt));
        let mut tx_buf = [0u8; 2048];
        let now = Instant::now();

        // 1) Feed legacy Ring 0 (ORB0 112B hdr, 236B payload, 2+4 RS) -> emits ORB2 64B hdr + HBK1 86B, 1+2 RS!
        let mut hb = HeartbeatPayload {
            born_epoch_ms: 1_796_000_000_000,
            total_laps: 1_329_595,
            star_mask: 0b11_1111,
            ..HeartbeatPayload::default()
        };
        for i in 0..6 {
            hb.stars[i] = (i as i64 + 1) * 1000;
        }
        let mut stripe = [0u8; DEFAULT_STRIPE_LEN];
        let hb_len = hb.encode(&mut stripe);
        let sl0 = hb_len.div_ceil(2);
        for si in 0..2usize {
            let mut pkt = OrbitPacket {
                ring_id: RING_HEARTBEAT,
                kind: PacketKind::Heartbeat,
                stripe_id: 0,
                shard_idx: si as u8,
                data_shards: 2,
                parity_shards: 4,
                lap: 1_329_595,
                epoch: 11,
                payload_len: sl0 as u16,
                ..OrbitPacket::default()
            };
            pkt.payload[..sl0].copy_from_slice(&stripe[si * sl0..(si + 1) * sl0]);
            pkt.set_route(&route);
            let _ = handle_stripe_shard(&sock, &cfg, &mut rt, &pkt, now, &mut tx_buf);
        }
        let mut r0_wire_bytes = 0usize;
        let mut r0_pkts = 0usize;
        let mut rx = [0u8; 2048];
        while let Ok((n, _)) = recv_sock.recv_from(&mut rx) {
            r0_wire_bytes += n;
            r0_pkts += 1;
            assert_eq!(&rx[0..4], b"ORB2");
            let dec = OrbitPacket::decode(&rx[..n]).unwrap();
            assert_eq!((dec.data_shards, dec.parity_shards), (1, 2));
            assert_eq!(dec.payload_len, 86);
            if dec.shard_idx == 0 {
                let hb_out =
                    HeartbeatPayload::decode(&dec.payload[..dec.payload_len as usize]).unwrap();
                assert_eq!(hb_out.total_laps, 1_329_596);
                assert_eq!(hb_out.star_mask, 0b11_1111);
                assert_eq!(hb_out.stars[5], 6000);
            }
        }
        assert_eq!(r0_pkts, 3);
        assert_eq!(r0_wire_bytes, 3 * (64 + 86)); // 450 B vs legacy 6 * (112 + 118) = 1,380 B!

        // 2) Feed legacy Ring 3 (ORB0 112B hdr, 1040B GBK0 payload, 2+2 RS) -> emits ORB2 + GBK1, 1+1 RS!
        let mut gb = GuestbookStripe::default();
        for (i, (n, m)) in [
            (&b"orbit"[..], &b"hello earth"[..]),
            (&b"cam"[..], &b"subsea ram"[..]),
        ]
        .iter()
        .enumerate()
        {
            gb.push(GuestbookEntry::sanitized(1_796_000_000_000, 100 + i as u64, n, m).unwrap());
        }
        let mut gb_stripe = [0u8; DEFAULT_STRIPE_LEN];
        let gb_len = gb.encode(&mut gb_stripe).unwrap();
        let sl3 = gb_len.div_ceil(2);
        for si in 0..2usize {
            let mut pkt = OrbitPacket {
                ring_id: RING_GUESTBOOK,
                kind: PacketKind::DataShard,
                stripe_id: 0,
                shard_idx: si as u8,
                data_shards: 2,
                parity_shards: 2,
                lap: 500,
                epoch: 11,
                payload_len: sl3 as u16,
                ..OrbitPacket::default()
            };
            pkt.payload[..sl3].copy_from_slice(&gb_stripe[si * sl3..(si + 1) * sl3]);
            pkt.set_route(&route);
            let _ = handle_stripe_shard(&sock, &cfg, &mut rt, &pkt, now, &mut tx_buf);
        }
        let mut r3_wire_bytes = 0usize;
        let mut r3_pkts = 0usize;
        while let Ok((n, _)) = recv_sock.recv_from(&mut rx) {
            r3_wire_bytes += n;
            r3_pkts += 1;
            assert_eq!(&rx[0..4], b"ORB2");
            let dec = OrbitPacket::decode(&rx[..n]).unwrap();
            assert_eq!((dec.data_shards, dec.parity_shards), (1, 1));
            if dec.shard_idx == 0 {
                let gb_out =
                    GuestbookStripe::decode(&dec.payload[..dec.payload_len as usize]).unwrap();
                assert_eq!(gb_out.count, 2);
                assert_eq!(&gb_out.entries[1].name[..3], b"cam");
            }
        }
        assert_eq!(r3_pkts, 2);
        assert!(
            r3_wire_bytes < 260,
            "expected <260 B UDP wire for 2-entry Ring 3 1+1, got {r3_wire_bytes}"
        ); // ~244 B vs legacy 4 * (112 + 520) = 2,528 B (>90% reduction!)
    }
}
