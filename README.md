# World Wide RAM (ORBIT)

    NAME
        orbit - planetary delay-line computer and compiler

    DESCRIPTION
        World Wide RAM stores all program memory in transit as 4+2
        Reed-Solomon UDP shards circulating across transoceanic fiber
        links (Iowa -> Frankfurt -> Tokyo -> Sydney -> Iowa). The local
        ALU holds zero persistent memory and survives SIGKILL at any
        instant. If circulation stops, all stored state is lost.

    SPECIFICATION
        docs/RFC-0001.txt   Wire format, GF(2^8) striping, control plane
        man/orbit.1         Operator manual page (`man ./man/orbit.1`)

## Topology

```text
                    L3 MAIN RAM (@ocean, ~2 MB @ ~350 ms RTT)
                    4+2 Dual-Ring Reed-Solomon UDP Photons
                                      |
     +--------------+   85 ms   +-----+-----+   120 ms   +-----------+
     |  HOME (ALU)  | --------> | FRANKFURT | ---------> |   TOKYO   |
     |  0 B local   | <-------- | reflector | <--------- | reflector |
     |  kill -9 ok  |  110 ms   +-----------+   110 ms   +-----+-----+
     +--------------+                                          |
                                                               v
                                                         +-----------+
                                                         |  SYDNEY   |
                                                         | reflector |
                                                         +-----------+
```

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
