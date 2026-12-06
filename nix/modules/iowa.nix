# Declarative NixOS configuration for Iowa (us-central1):
#   - orbit-alu (stateless UDP :9000, supports signed NixOS closure OTA switches)
#   - orbit-mission-control (zero-disk ocean HTTP :8080 / UDP :9900; ZERO HTML/RFC in /nix/store)
#   - Caddy automatic HTTPS (Let's Encrypt + ZeroSSL fallback, persistent cert disk at /var/lib/caddy)
{ config, lib, pkgs, orbitPkg, missionControlPkg, ... }:
let
  cfg = config.services.orbit;
  iowaCfg = config.services.orbit.iowa;
in {
  options.services.orbit.iowa = {
    enable = lib.mkEnableOption "ORBIT Iowa ALU + zero-disk Mission Control observatory";
    domain = lib.mkOption {
      type = lib.types.str;
      default = "worldwideram.com";
    };
    enableCaddy = lib.mkOption {
      type = lib.types.bool;
      default = true;
    };
    caddyCertDevice = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = "/dev/disk/by-id/google-orbit-caddy-certs";
      description = "Optional dedicated persistent disk strictly for Caddy TLS certs (/var/lib/caddy).";
    };
    maxClients = lib.mkOption {
      type = lib.types.int;
      default = 1000;
    };
  };

  config = lib.mkIf iowaCfg.enable {
    networking.hostName = "iowa";
    networking.firewall.allowedTCPPorts = lib.mkIf iowaCfg.enableCaddy [ 80 443 ];
    networking.firewall.allowedUDPPorts = [ 9000 9900 ];

    # Mount dedicated persistent disk strictly for Caddy ACME certs (zero AoC/Ring state!).
    fileSystems."/var/lib/caddy" = lib.mkIf (iowaCfg.enableCaddy && iowaCfg.caddyCertDevice != null) {
      device = iowaCfg.caddyCertDevice;
      fsType = "ext4";
      autoFormat = true;
      options = [ "nofail" ];
    };

    # Systemd holds UDP :9000 permanently and hands fd 3 (`LISTEN_FDS=1`) to orbit-alu,
    # so datagrams arriving during SIGKILL or NixOS OTA restarts wait in the 4 MB kernel queue.
    systemd.sockets.orbit-alu = {
      description = "ORBIT Stateless Planetary ALU UDP :9000 Socket (zero-drop restart handoff)";
      wantedBy = [ "sockets.target" ];
      unitConfig = {
        X-RestartIfChanged = false;
        X-StopIfChanged = false;
      };
      socketConfig = {
        ListenDatagram = "0.0.0.0:9000";
        ReceiveBuffer = "4M";
        SendBuffer = "4M";
      };
    };

    systemd.services.orbit-alu = {
      description = "ORBIT Stateless Planetary ALU (Iowa / us-central1)";
      requires = [ "orbit-alu.socket" ];
      after = [ "orbit-alu.socket" "network-online.target" ] ++ lib.optional cfg.secretFromGceMetadata "orbit-fetch-secret.service";
      wants = [ "network-online.target" ] ++ lib.optional cfg.secretFromGceMetadata "orbit-fetch-secret.service";
      wantedBy = [ "multi-user.target" ];
      stopIfChanged = false;
      path = [ pkgs.nix pkgs.curl pkgs.systemd pkgs.coreutils ];
      environment = {
        ORBIT_BIND = "0.0.0.0:9000";
        ORBIT_HOME = "127.0.0.1:9000";
        ORBIT_TELEMETRY = "127.0.0.1:9900";
        ORBIT_NIX_HOST = "iowa";
        ORBIT_NIX_CACHE_URL = cfg.nixCacheUrl;
        ORBIT_COMPACT_WIRE = "1";
        ORBIT_RING0_RS = "1+2";
        ORBIT_RING3_RS = "1+1";
      };
      serviceConfig = {
        EnvironmentFile = cfg.secretFile;
        ExecStart = "${orbitPkg}/bin/orbit-alu";
        Restart = "always";
        RestartSec = "100ms";
        MemoryMax = "256M";
      };
    };

    systemd.services.orbit-mission-control = {
      description = "ORBIT Zero-Disk Ocean HTTP Gateway & Telemetry Server";
      after = [ "network-online.target" ] ++ lib.optional cfg.secretFromGceMetadata "orbit-fetch-secret.service";
      wants = [ "network-online.target" ] ++ lib.optional cfg.secretFromGceMetadata "orbit-fetch-secret.service";
      wantedBy = [ "multi-user.target" ];
      environment = {
        ORBIT_HOME = "127.0.0.1:9000";
        ORBIT_HTTP_PORT = "8080";
        ORBIT_TEL_PORT = "9900";
        ORBIT_MAX_CLIENTS = toString iowaCfg.maxClients;
      };
      serviceConfig = {
        EnvironmentFile = cfg.secretFile;
        ExecStart = "${missionControlPkg}/bin/orbit-mission-control";
        Restart = "always";
        RestartSec = "1s";
        LimitNOFILE = 65536;
        # Strict read-only sandbox: mathematically unable to write any file to disk!
        # Note: systemd reads EnvironmentFile as root before dropping privileges to DynamicUser.
        DynamicUser = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
      };
    };

    services.caddy = lib.mkIf iowaCfg.enableCaddy {
      enable = true;
      email = "ops@${iowaCfg.domain}";
      virtualHosts."${iowaCfg.domain}".extraConfig = ''
        reverse_proxy 127.0.0.1:8080 {
          flush_interval -1
        }
      '';
      virtualHosts."www.${iowaCfg.domain}".extraConfig = ''
        redir https://${iowaCfg.domain}{uri} permanent
      '';
      virtualHosts."nic.wwram.net".extraConfig = ''
        redir https://${iowaCfg.domain}/RFC-0001.txt permanent
      '';
    };
  };
}
