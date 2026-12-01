# Declarative NixOS module for eternal stateless cloud reflectors (Frankfurt, Tokyo, Sydney).
{ config, lib, pkgs, orbitPkg, ... }:
let
  cfg = config.services.orbit;
  refCfg = config.services.orbit.reflector;
in {
  options.services.orbit.reflector = {
    enable = lib.mkEnableOption "ORBIT eternal source-routed stateless UDP reflector";
    region = lib.mkOption { type = lib.types.str; default = "frankfurt"; };
    regionId = lib.mkOption { type = lib.types.int; default = 1; };
    port = lib.mkOption { type = lib.types.port; default = 9101; };
    telemetry = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = "10.128.0.10:9900";
    };
  };

  config = lib.mkIf refCfg.enable {
    networking.hostName = refCfg.region;
    networking.firewall.allowedUDPPorts = [ refCfg.port ];

    # Systemd holds the reflector UDP port permanently across SIGKILL and NixOS OTA switches,
    # keeping incoming shards queued in the 4 MB kernel buffer so zero packets hit a closed port.
    systemd.sockets.orbit-reflector = {
      description = "ORBIT Reflector UDP :${toString refCfg.port} Socket (zero-drop restart handoff)";
      wantedBy = [ "sockets.target" ];
      unitConfig = {
        X-RestartIfChanged = false;
        X-StopIfChanged = false;
      };
      socketConfig = {
        ListenDatagram = "0.0.0.0:${toString refCfg.port}";
        ReceiveBuffer = "4M";
        SendBuffer = "4M";
      };
    };

    systemd.services.orbit-reflector = {
      description = "ORBIT Eternal Stateless Reflector (${refCfg.region})";
      requires = [ "orbit-reflector.socket" ];
      after = [ "orbit-reflector.socket" "network-online.target" ] ++ lib.optional cfg.secretFromGceMetadata "orbit-fetch-secret.service";
      wants = [ "network-online.target" ] ++ lib.optional cfg.secretFromGceMetadata "orbit-fetch-secret.service";
      wantedBy = [ "multi-user.target" ];
      stopIfChanged = false;
      path = [ pkgs.nix pkgs.curl pkgs.systemd pkgs.coreutils ];
      environment = {
        ORBIT_BIND = "0.0.0.0:${toString refCfg.port}";
        ORBIT_REGION = refCfg.region;
        ORBIT_REGION_ID = toString refCfg.regionId;
        ORBIT_NIX_HOST = refCfg.region;
        ORBIT_NIX_CACHE_URL = cfg.nixCacheUrl;
      } // lib.optionalAttrs (refCfg.telemetry != null) {
        ORBIT_TELEMETRY = refCfg.telemetry;
      };
      serviceConfig = {
        EnvironmentFile = cfg.secretFile;
        ExecStart = "${orbitPkg}/bin/orbit-reflector";
        Restart = "always";
        RestartSec = "100ms";
        MemoryMax = "256M";
      };
    };
  };
}
