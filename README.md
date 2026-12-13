# World Wide RAM (ORBIT)

    NAME
        orbit - planetary delay-line computer and compiler

    DESCRIPTION
        World Wide RAM stores all program memory in transit as 4+2
        Reed-Solomon UDP shards circulating across transoceanic fiber
        links (Iowa -> Frankfurt -> Tokyo -> Sydney -> Iowa). The local
        ALU holds zero persistent memory. Tested on the simulator with a
        SIGKILL every second: a kill costs about a lap and changed no
        answer in 672 runs; a stripe can still be lost to packet loss
        alone (RFC-0001 section 1.1). Not yet deployed. If circulation
        stops, all stored state is lost.

    SPECIFICATION
        docs/RFC-0001.txt   Wire format, GF(2^8) striping, control plane
        man/orbit.1         Operator manual page (`man ./man/orbit.1`)

## Topology

```text
     L3 MAIN RAM (@ocean, 2 MB budget, ~1.1 MB fits, ~323 ms lap in the twin)
                    4+2 Dual-Ring Reed-Solomon UDP Photons
                                      |
     +--------------+   ~0 ms   +-----+-----+   85 ms    +-----------+
     |  HOME (ALU)  | --------> | FRANKFURT | ---------> |   TOKYO   |
     |  0 B local   | <-------- | reflector | <--------- | reflector |
     |  kill -9 sim |   87 ms   +-----------+   122 ms   +-----+-----+
     +--------------+                                          |
                                                               v 120 ms
                                                         +-----------+
                                                         |  SYDNEY   |
                                                         | reflector |
                                                         +-----------+
     Sydney -> Home 110 ms. Delays are the Digital Twin's (orbit-sim), added by
     the sending reflector; westbound adds 2 ms. No production RTT is measured.
```

## Regression tests

On x86-64 Linux, run the same sandboxed check as CI from the repo root.

```sh
nix build .#test --no-link -L
```

Nix caches successful builds. Web changes reuse the tested Rust binaries.
The suite checks the compiler and VM, simulated loss and restarts, and the
packed page against a local six-reflector network. It uses generated grids
and public samples. No cloud credentials, private puzzle inputs or KVM are
needed. For the separate four-VM systemd check, run
`nix build .#checks.x86_64-linux.planetary-vm-test --no-link -L` with KVM.

## Quickstart

Launch the local 4-continent Digital Twin and read-only observatory (`http://localhost:8080`):

```sh
./orbit-demo.sh
```

In a second terminal:

```sh
./target/release/orbit status
./target/release/orbit check examples/day0_sum.orb
./target/release/orbit check examples/bad_reg_overflow.orb
./target/release/orbit run examples/day0_sum.orb --input examples/day0_input.txt
./target/release/orbit inject examples/day0_sum.orb --input examples/day0_input.txt
./target/release/orbit hibernate
./target/release/orbit wake
./target/release/orbit reroute --hops 0@127.0.0.1:9000,1@127.0.0.1:9101,2@127.0.0.1:9102
./target/release/orbit deploy-wave 2
```

## Resilience and independent stripe execution

Use a temporary working directory without `.orbit.env` for the Digital Twin.
Clear any cloud `ORBIT_*` overrides and pass `--home 127.0.0.1:9000` to local
commands. The following options are opt-in.

- `orbit-sim --dual-provider --blackout-target primary --blackout-at-ms 5000 --blackout-ms 1000`
  starts reflector sets on loopback ports 9101–9103 and 9201–9203. The outage
  starts five seconds after simulator startup. Targets are `home`, `primary`,
  `secondary` and `all`. Timed tests default to zero random loss and jitter.
- `orbit-alu --resilient` enables HBK2 when it saves bytes, adds a second
  reflector circuit for chamber B on three-reflector routes, and adds one
  parity shard for ten seconds after confirmed loss, subject to shard limits.
  Baselines are 1+2 for the heartbeat, 4+1 for the standard web stripe and
  1+1 for a compact guestbook that fits one data shard. Use dual-chamber
  publishing for Ring 2 protection. Both routes still share Home.
- To separate providers, pass both `--primary-hops 127.0.0.1:9101,127.0.0.1:9102,127.0.0.1:9103`
  and `--secondary-hops 127.0.0.1:9201,127.0.0.1:9202,127.0.0.1:9203` to
  `orbit-alu`. This enables resilient mode. Each list gives three distinct
  reflector addresses in the same region order. Home assigns the two paths
  on re-emission. For immediate separation, launch via `--entry 127.0.0.1:9000`
  in the twin. Send reflector-side controls to both paths.
- `orbit run` and `orbit inject` accept `--map-laps N` (0–255). Every stripe
  runs its first N passes independently with private inline registers.
  Store partial results in the packet. The last stripe's registers seed
  ordered reduction, where the program can commit a star. See
  [parallel_trees.orb](examples/parallel_trees.orb) for an ASCII example
  with `--map-laps 1`. The default is zero.

Upgrade Mission Control before the reflectors for WHP1 telemetry. Use a
map-aware ALU before injecting mapped jobs. Before reverting to an older
ALU, finish those jobs and run the current ALU with just `--compact-wire`
until both heartbeat chambers have re-encoded as HBK1.

## Components

| Path | Description |
| :--- | :--- |
| [`docs/RFC-0001.txt`](docs/RFC-0001.txt) | 72-column protocol specification |
| [`man/orbit.1`](man/orbit.1) | Unix manual page (`man ./man/orbit.1`) |
| [`crates/orbit-proto`](crates/orbit-proto) | Wire format, source routing, GF(2^8) Reed-Solomon, SHA-256 / HMAC-SHA256 |
| [`crates/orbit-lang`](crates/orbit-lang) | `.orb` compiler, `@reg`/`@regional`/`@ocean` physics checker, `kill -9` checker |
| [`crates/orbit-vm`](crates/orbit-vm) | Stateless `orbit-alu` executor and `orbit-assassin` (`SIGKILL` supervisor) |
| [`crates/orbit-reflector`](crates/orbit-reflector) | Zero-buffer stateless reflector, Golden Wave OTA, and signed route splicing |
| [`crates/orbit-sim`](crates/orbit-sim) | Local 4-continent Digital Twin |
| [`crates/orbit-cli`](crates/orbit-cli) | `orbit` CLI (`check`, `compile`, `run`, `ignite`, `inject`, `hibernate`, `wake`, `reroute`, `abort`, `deploy-wave`, `status`) |
| [`mission-control`](mission-control) | High-scale read-only SSE fan-out server (`:8080`) and 1994-style HTML observatory |
| [`infra/opentofu`](infra/opentofu) | GCP Premium Tier OpenTofu IaC (Global VPC, 3 reflectors, Caddy Mission Control) |
| [`infra/k8s`](infra/k8s) | Kubernetes Deployment + HPA for scaling the public observatory |
| [`flake.nix`](flake.nix) | Nix packages, devShell, `nixosModules.reflector`, and OCI container image |
