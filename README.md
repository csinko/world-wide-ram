# ORBIT

**A computer with zero RAM and zero hard drive.**

Its L1 cache is sound waves in your room (`@air`), its main RAM is mid-flight photons orbiting Earth through undersea fiber-optic cables (`@ocean`), a chaos assassin runs `kill -9` on the local CPU every 10 seconds to prove it holds zero state, software updates circle the planet in 350 milliseconds without SSH, and its heartbeat must stay alive nonstop for all 25 days of Advent of Code.

---

## How It Works

```
                 ┌───────────────────────────────────────────┐
                 │  L3 MAIN RAM (@ocean, ~2 MB @ ~350ms RTT) │
                 │  4+2 Dual-Ring Reed-Solomon UDP Photons   │
                 └─────────────────────┬─────────────────────┘
                                       │
      ┌──────────────┐    85ms    ┌────┴──────┐    120ms    ┌───────────┐
      │  HOME (ALU)  │ ─────────▶ │ FRANKFURT │ ──────────▶ │   TOKYO   │
      │  0 B local   │ ◀───────── │ reflector │ ◀────────── │ reflector │
      │ `kill -9`ed! │    110ms   └───────────┘    110ms    └─────┬─────┘
      └──────┬───────┘                                            │
             │ 35ms sonar                                         ▼
      ┌──────┴───────┐                                      ┌───────────┐
      │ @air L1 (16B)│                                      │  SYDNEY   │
      │  Room Sound  │                                      │ reflector │
      └──────────────┘                                      └───────────┘
```

### Key Properties
* **Zero External Rust Dependencies:** Pure-Rust GF(2^8) Cauchy Reed-Solomon (`4+2`), SHA-256 / HMAC-SHA256, lexer, parser, physics checker, bytecode compiler, stateless VM, and UDP reflectors — compiles in `<1s` and is 100% auditable.
* **Compile-Time Physics & `kill -9` Checker (`orbit-lang`):**
  * `@air` is physically capped at **16 bytes** (sound waves in room air at ~35ms RTT). Exceeding it is a compile error (`E042`).
  * Declaring unannotated local RAM is a compile error (`E009`) because it would vanish on `kill -9`.
* **25-Day Dual-Chamber Heartbeat (`Ring 0`):** Two staggered Reed-Solomon heartbeat chambers (`lub-dub`) keep all solved stars and uptime orbiting Earth nonstop with zero bytes on disk.
* **Zero-SSH Control Plane:**
  * `orbit hibernate` / `orbit wake` — splice your laptop out of the live ring (pure cloud orbit while you sleep) and splice back in mid-flight.
  * `orbit reroute` — dynamically add/remove continents mid-flight via signed source-route control packets.
  * `orbit deploy-wave <v>` — cryptographically signed Golden Wave OTA rolling across all continents in ~350ms with a 2-second anti-brick watchdog.
  * `orbit abort --ring 1` — cleanly flush a daily workspace ring without touching the 25-day Heartbeat.

---

## 1-Command Local Quickstart

```bash
# Run the full 4-Continent Digital Twin + Mission Control (http://localhost:8080)
./orbit-demo.sh
```

Then in a second terminal:
```bash
# Check live heartbeat, photon duty cycle, ECC heals, and kill-9 survivals
./target/release/orbit status

# Compile-check a valid .orb program vs. one that breaks physics / zero-RAM rules
./target/release/orbit check examples/day0_sum.orb
./target/release/orbit check examples/bad_air_overflow.orb

# Inject a live AoC program + input into Ring 1 (Heartbeat Ring 0 stays untouched)
./target/release/orbit inject examples/day0_sum.orb --input examples/day0_input.txt

# Splice Home OUT (pure cloud orbit) and BACK IN mid-flight — zero SSH!
./target/release/orbit hibernate
./target/release/orbit wake

# Dynamically reroute continents mid-flight (e.g. drop Sydney -> Home/Frankfurt/Tokyo)
./target/release/orbit reroute --hops 0@127.0.0.1:9000,1@127.0.0.1:9101,2@127.0.0.1:9102

# Launch a signed Golden Wave OTA v2 across every continent in ~350ms (zero SSH!)
./target/release/orbit deploy-wave 2
```

---

## Deploying to Real Global Cloud Nodes (Day 0)

Deploy the eternal 15-line source-routed reflector **once** to 3 cheap VPSes (e.g., Frankfurt, Tokyo, Sydney), then close SSH for the rest of December:

```bash
cargo build --release --bin orbit-reflector
./deploy/deploy-reflector.sh root@fra.example.com frankfurt 1 <YOUR_IP>:9900 <SECRET> 9101
./deploy/deploy-reflector.sh root@tyo.example.com tokyo     2 <YOUR_IP>:9900 <SECRET> 9102
./deploy/deploy-reflector.sh root@syd.example.com sydney    3 <YOUR_IP>:9900 <SECRET> 9103
```

Then ignite your real planetary ring:
```bash
./target/release/orbit ignite \
  --home <YOUR_PUBLIC_IP>:9000 \
  --hops <FRA_IP>:9101,<TYO_IP>:9102,<SYD_IP>:9103
```

---

## Workspace Layout

| Path | Description |
| :--- | :--- |
| [`crates/orbit-proto`](crates/orbit-proto) | Wire format, source-routed itinerary headers, GF(2^8) Reed-Solomon, SHA-256 / HMAC-SHA256 |
| [`crates/orbit-lang`](crates/orbit-lang) | `.orb` compiler, physics memory checker, `kill -9` checker, compact `.orbc` bytecode emitter |
| [`crates/orbit-vm`](crates/orbit-vm) | Stateless `orbit-alu` executor + `orbit-assassin` (`SIGKILL` chaos supervisor) |
| [`crates/orbit-reflector`](crates/orbit-reflector) | Eternal zero-buffer bounce node + Golden Wave OTA + signed live route splicing |
| [`crates/orbit-sim`](crates/orbit-sim) | Local 4-continent Digital Twin + 16-byte `@air` room-sonar loop |
| [`crates/orbit-cli`](crates/orbit-cli) | `orbit` CLI (`check`, `compile`, `ignite`, `inject`, `hibernate`, `wake`, `reroute`, `abort`, `deploy-wave`, `status`) |
| [`mission-control`](mission-control) | Passive read-only telemetry tap & simple functional live dashboard (`:8080`) |
| [`examples`](examples) | Sample `.orb` programs & test inputs |
