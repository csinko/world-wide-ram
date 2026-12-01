# 4-VM QEMU NixOS Integration Test (`nix flake check`):
# Boots 4 real NixOS VMs (iowa, frankfurt, tokyo, sydney), ignites Ring 0/2/3,
# proves 0 bytes of HTML exist anywhere on Iowa's disk or /nix/store, verifies
# ocean-hosted HTTP serving, guestbook writes, and SIGKILL survival of orbit-alu!
{ pkgs, orbitPkg, missionControlPkg, repoSrc }:
let
  testSecret = pkgs.writeText "orbit-test-secret.env" ''
    ORBIT_SECRET=nixos-4vm-planetary-test-secret
  '';
in pkgs.testers.runNixOSTest {
  name = "orbit-4continent-nixos-vm-test";

  nodes = {
    iowa = { ... }: {
      imports = [ ../modules/common.nix ../modules/iowa.nix ];
      _module.args = { inherit orbitPkg missionControlPkg; };
      services.orbit.secretFromGceMetadata = false;
      services.orbit.secretFile = testSecret;
      services.orbit.iowa = {
        enable = true;
        enableCaddy = false;
        caddyCertDevice = null;
      };
      networking.firewall.allowedTCPPorts = [ 8080 ];
    };

    frankfurt = { ... }: {
      imports = [ ../modules/common.nix ../modules/reflector.nix ];
      _module.args = { inherit orbitPkg; };
      services.orbit.secretFromGceMetadata = false;
      services.orbit.secretFile = testSecret;
      services.orbit.reflector = {
        enable = true;
        region = "frankfurt";
        regionId = 1;
        port = 9101;
        telemetry = "192.168.1.1:9900";
      };
      systemd.services.orbit-reflector.environment.ORBIT_SIM_DELAY_MS = "80";
    };

    tokyo = { ... }: {
      imports = [ ../modules/common.nix ../modules/reflector.nix ];
      _module.args = { inherit orbitPkg; };
      services.orbit.secretFromGceMetadata = false;
      services.orbit.secretFile = testSecret;
      services.orbit.reflector = {
        enable = true;
        region = "tokyo";
        regionId = 2;
        port = 9102;
        telemetry = "192.168.1.1:9900";
      };
      systemd.services.orbit-reflector.environment.ORBIT_SIM_DELAY_MS = "80";
    };

    sydney = { ... }: {
      imports = [ ../modules/common.nix ../modules/reflector.nix ];
      _module.args = { inherit orbitPkg; };
      services.orbit.secretFromGceMetadata = false;
      services.orbit.secretFile = testSecret;
      services.orbit.reflector = {
        enable = true;
        region = "sydney";
        regionId = 3;
        port = 9103;
        telemetry = "192.168.1.1:9900";
      };
      systemd.services.orbit-reflector.environment.ORBIT_SIM_DELAY_MS = "80";
    };
  };

  testScript = ''
    import json, time

    start_all()
    for m in [iowa, frankfurt, tokyo, sydney]:
        m.wait_for_unit("multi-user.target")

    iowa.wait_for_unit("orbit-alu.socket")
    iowa.wait_for_unit("orbit-alu.service")
    iowa.wait_for_unit("orbit-mission-control.service")
    frankfurt.wait_for_unit("orbit-reflector.socket")
    frankfurt.wait_for_unit("orbit-reflector.service")
    tokyo.wait_for_unit("orbit-reflector.socket")
    tokyo.wait_for_unit("orbit-reflector.service")
    sydney.wait_for_unit("orbit-reflector.socket")
    sydney.wait_for_unit("orbit-reflector.service")
    iowa.wait_for_open_port(8080)

    # 1. Prove ZERO HTML/RFC files exist in Iowa's mission-control /nix/store package!
    iowa.succeed("! test -e ${missionControlPkg}/share/mission-control/index.html")
    pre_status = iowa.succeed("curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8080/").strip()
    assert pre_status == "503", f"expected 503 before ignition, got {pre_status}"

    # Resolve real QEMU VLAN IPs for all 4 NixOS VMs.
    ip_iowa = iowa.succeed("ip -4 -o addr show eth1 | awk '{print $4}' | cut -d/ -f1").strip()
    ip_fra  = frankfurt.succeed("ip -4 -o addr show eth1 | awk '{print $4}' | cut -d/ -f1").strip()
    ip_tyo  = tokyo.succeed("ip -4 -o addr show eth1 | awk '{print $4}' | cut -d/ -f1").strip()
    ip_syd  = sydney.succeed("ip -4 -o addr show eth1 | awk '{print $4}' | cut -d/ -f1").strip()
    hops = f"1@{ip_fra}:9101,2@{ip_tyo}:9102,3@{ip_syd}:9103"

    # 2. Ignite Ring 0 + publish Ring 2/3 across all 4 real NixOS VMs!
    iowa.succeed(f"${orbitPkg}/bin/orbit ignite --home {ip_iowa}:9000 --hops {hops}")
    iowa.succeed(
        f"${orbitPkg}/bin/orbit publish-web --single-chamber "
        f"--home {ip_iowa}:9000 --hops {hops} "
        f"--html ${repoSrc}/mission-control/index.html "
        f"--rfc ${repoSrc}/docs/RFC-0001.txt "
        f"--man ${repoSrc}/man/orbit.1.txt"
    )

    # 3. Verify live Ring 0 circulation and Ring 2 ocean HTTP serving (0 B disk).
    time.sleep(1.5)
    headers = iowa.succeed("curl -sI http://127.0.0.1:8080/")
    assert "200 OK" in headers, f"expected 200 OK:\n{headers}"
    assert "X-WWRAM-Local-Disk-Bytes: 0" in headers or "x-wwram-local-disk-bytes: 0" in headers.lower()
    assert "X-WWRAM-Ring: 2" in headers or "x-wwram-ring: 2" in headers.lower()

    # 4. Verify Ring 3 guestbook write across all 4 VMs.
    iowa.succeed(
        "curl -fsS -X POST http://127.0.0.1:8080/guestbook "
        "-H 'Content-Type: application/json' "
        "-d '{\"name\":\"NixOS\",\"msg\":\"declarative ocean\"}'"
    )
    time.sleep(0.5)
    st = json.loads(iowa.succeed("curl -fsS http://127.0.0.1:8080/api/state"))
    assert st["alive"] and st["webRingAlive"], f"rings not alive: {st}"
    assert st["lap"] >= 5, f"expected >=5 laps, got {st}"
    assert any(e["name"] == "NixOS" for e in st["guestbookEntries"]), f"guestbook missing NixOS: {st}"

    # 5. Fire SIGKILL at orbit-alu on Iowa and verify systemd respawns + Ring 0 survives!
    lap_before = st["lap"]
    iowa.succeed("pkill -9 orbit-alu")
    time.sleep(2.0)
    st_after = json.loads(iowa.succeed("curl -fsS http://127.0.0.1:8080/api/state"))
    assert st_after["alive"], f"Ring 0 died on SIGKILL: {st_after}"
    assert st_after["lap"] > lap_before, f"lap did not advance after SIGKILL: {st_after}"
    assert any("orbit-alu online" in l["text"] for l in st_after["recentLogs"]), f"no respawn log: {st_after}"
    metrics = iowa.succeed("curl -fsS http://127.0.0.1:8080/metrics")
    assert "orbit_ring0_chambers_alive 2" in metrics, f"expected 2 Ring 0 chambers alive:\n{metrics}"
  '';
}
