# World Wide RAM (`ORBIT`)

*Every byte takes the scenic route.*

A zero-RAM, zero-disk planetary delay-line computer and programming language built for Advent of Code. Program state never lives in local memory—its 16-byte register file (`@reg`) rides inside packet headers, its main memory (`@ocean`) circulates continuously around Earth as 4+2 Reed-Solomon UDP shards across undersea cables, the local CPU survives `kill -9` at any instant, and updates roll around the globe in ~350 ms without SSH.

---

## Architecture

```text
                 ┌───────────────────────────────────────────┐
                 │  L3 MAIN RAM (@ocean, ~2 MB @ ~350ms RTT) │
                 │  4+2 Dual-Ring Reed-Solomon UDP Photons   │
                 └─────────────────────┬─────────────────────┘
                                       │
      ┌──────────────┐    85ms    ┌────┴──────┐    120ms    ┌───────────┐
      │  HOME (ALU)  │ ─────────▶ │ FRANKFURT │ ──────────▶ │   TOKYO   │
      │  0 B local   │ ◀───────── │ reflector │ ◀────────── │ reflector │
      │ `kill -9`ed  │    110ms   └───────────┘    110ms    └─────┬─────┘
      └──────────────┘                                            │
                                                                  ▼
                                                            ┌───────────┐
                                                            │  SYDNEY   │
                                                            │ reflector │
                                                            └───────────┘
```

### Design Principles
* **Zero External Rust Dependencies:** Pure-Rust GF(2^8) Cauchy Reed-Solomon (`4+2`), FIPS 180-4 SHA-256 / RFC 2104 HMAC-SHA256, `.orb` lexer/parser/checker/compiler, stateless VM, and UDP reflectors. Builds in ~1 second and is small enough to read cover-to-cover.
* **Compile-Time Physics & `kill -9` Checker (`orbit-lang`):**
  * `@reg` is capped at **16 bytes** (in-packet L1 register header; overflow emits `E042`).
  * Unannotated top-level local variables fail compilation (`E009`) because they would vanish on `kill -9`.
* **Real Stakes:** Reflectors are pure zero-buffer forwarders—no hidden cloud memory, no disk checkpoints. Keeping the Dual-Chamber Heartbeat alive for 25 straight days depends on real Reed-Solomon erasure coding and live operational discipline.
* **Nix + OpenTofu + K8s + CI/CD:**
  * [`flake.nix`](flake.nix) builds reproducible Rust packages, a declarative NixOS reflector module, and an OCI container image for Mission Control.
  * [`infra/opentofu`](infra/opentofu) provisions the GCP Premium Tier Global VPC, 3 bare-VM reflectors (Frankfurt, Tokyo, Sydney), and Mission Control with automatic Caddy HTTPS.
  * [`infra/k8s/mission-control.yaml`](infra/k8s/mission-control.yaml) scales the public read-only observatory (`2 -> 10` pods via HPA) if traffic spikes.
  * [`.github/workflows`](.github/workflows) runs CI (`cargo fmt --check`, `-D warnings` tests/build, compiler checks, Node syntax) and tagged CD releases.

---

## Quickstart (Local 4-Continent Digital Twin)

```bash
# Optional: copy orbit.env.example -> .orbit.env to customize defaults
./orbit-demo.sh
```

Open `http://localhost:8080` for the hand-typed 1994-style **World Wide RAM** observatory, then try in a second terminal:

```bash
./target/release/orbit status
./target/release/orbit check examples/day0_sum.orb
./target/release/orbit check examples/bad_reg_overflow.orb
./target/release/orbit inject examples/day0_sum.orb --input examples/day0_input.txt
./target/release/orbit hibernate
./target/release/orbit wake
./target/release/orbit reroute --hops 0@127.0.0.1:9000,1@127.0.0.1:9101,2@127.0.0.1:9102
./target/release/orbit deploy-wave 2
```

---

## Workspace Layout

| Path | Description |
| :--- | :--- |
| [`crates/orbit-proto`](crates/orbit-proto) | Wire format, source-routed itineraries, GF(2^8) Reed-Solomon, SHA-256 / HMAC-SHA256 |
| [`crates/orbit-lang`](crates/orbit-lang) | `.orb` compiler, `@reg`/`@regional`/`@ocean` physics checker, `kill -9` checker, `.orbc` emitter |
| [`crates/orbit-vm`](crates/orbit-vm) | Stateless `orbit-alu` executor and `orbit-assassin` (`SIGKILL` supervisor) |
| [`crates/orbit-reflector`](crates/orbit-reflector) | Eternal zero-buffer bounce node, Golden Wave OTA, and signed route splicing |
| [`crates/orbit-sim`](crates/orbit-sim) | Local 4-continent Digital Twin |
| [`crates/orbit-cli`](crates/orbit-cli) | `orbit` CLI (`check`, `compile`, `ignite`, `inject`, `hibernate`, `wake`, `reroute`, `abort`, `deploy-wave`, `status`) |
| [`mission-control`](mission-control) | High-scale read-only telemetry fan-out server (`:8080`) and 1994-style HTML observatory |
| [`infra/opentofu`](infra/opentofu) | GCP Premium Tier OpenTofu IaC (Global VPC + Frankfurt/Tokyo/Sydney + Caddy Mission Control) |
| [`infra/k8s`](infra/k8s) | Kubernetes Deployment + HPA for horizontally scaling the public observatory |
| [`flake.nix`](flake.nix) | Reproducible Nix packages, devShell, `nixosModules.reflector`, and OCI image |
