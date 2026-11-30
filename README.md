# ORBIT

**A computer with zero RAM and zero hard drive.**

Its 16-byte register file rides directly inside circulating packet headers (`@reg`), its main RAM is mid-flight photons orbiting Earth through undersea fiber-optic cables (`@ocean`), a chaos assassin can `kill -9` the local CPU at any instant without losing state, updates circle the planet in ~350ms without SSH, and its heartbeat must stay alive nonstop for all 25 days of Advent of Code.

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
      └──────────────┘                                            │
                                                                  ▼
                                                            ┌───────────┐
                                                            │  SYDNEY   │
                                                            │ reflector │
                                                            └───────────┘
```

### Architecture & Infrastructure
* **Zero External Rust Dependencies:** Pure-Rust GF(2^8) Cauchy Reed-Solomon (`4+2`), SHA-256 / HMAC-SHA256, lexer, parser, physics checker, bytecode compiler, stateless VM, and UDP reflectors — builds in `<1s`.
* **Compile-Time Physics & `kill -9` Checker (`orbit-lang`):**
  * `@reg` is capped at **16 bytes** (in-packet L1 register header). Exceeding it fails compilation (`E042`).
  * Declaring unannotated local RAM fails compilation (`E009`).
* **Real Stakes (No Artificial Cloud Healers):** Bounce nodes are strictly zero-buffer stateless forwarders. Keeping the Dual-Chamber Heartbeat alive for 25 straight days relies on real Reed-Solomon fault tolerance + careful live operations.
* **Nix + IaC + CI/CD:**
  * [`flake.nix`](flake.nix) builds reproducible Rust packages, a declarative **NixOS reflector module**, and a reproducible **OCI container image** for Mission Control.
  * [`infra/opentofu`](infra/opentofu) provisions the 3 bare-VPS reflectors with UDP-only firewall rules (zero K8s overhead on the fiber path).
  * [`infra/k8s/mission-control.yaml`](infra/k8s/mission-control.yaml) scales the **public read-only Mission Control viewer tier** (`2 → 10` pods via HPA, 10 Hz coalesced SSE fan-out, slow-client backpressure protection, `/healthz` + `/metrics`).
  * [`.github/workflows`](.github/workflows) runs CI (`cargo test`, release build, compiler checks, Node syntax) and CD (checksummed release binaries + Nix-built GHCR OCI image on tags).

---

## 1-Command Local Quickstart

```bash
# Optional: copy orbit.env.example -> .orbit.env to customize defaults
./orbit-demo.sh
```

Then in a second terminal:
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
| [`crates/orbit-proto`](crates/orbit-proto) | Wire format, source-routed itinerary headers, GF(2^8) Reed-Solomon, SHA-256 / HMAC-SHA256 |
| [`crates/orbit-lang`](crates/orbit-lang) | `.orb` compiler, `@reg`/`@regional`/`@ocean` physics checker, `kill -9` checker, `.orbc` emitter |
| [`crates/orbit-vm`](crates/orbit-vm) | Stateless `orbit-alu` executor + `orbit-assassin` (`SIGKILL` supervisor) |
| [`crates/orbit-reflector`](crates/orbit-reflector) | Eternal zero-buffer bounce node + Golden Wave OTA + signed live route splicing |
| [`crates/orbit-sim`](crates/orbit-sim) | Local 4-continent Digital Twin |
| [`crates/orbit-cli`](crates/orbit-cli) | `orbit` CLI with `.orbit.env` / `ORBIT_*` auto-config & `--format ints\|ascii` |
| [`mission-control`](mission-control) | High-scale read-only telemetry fan-out server (`:8080`, `/events`, `/api/state`, `/healthz`, `/metrics`) |
| [`infra/opentofu`](infra/opentofu) | OpenTofu IaC for bare global reflector VPSes (UDP-only firewall, zero SSH post-Day 0) |
| [`infra/k8s`](infra/k8s) | Kubernetes Deployment + HPA for scaling the public read-only observatory |
| [`flake.nix`](flake.nix) | Nix packages, devShell, `nixosModules.reflector`, and reproducible OCI container image |
