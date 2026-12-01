# Common declarative NixOS baseline for all 4 planetary ORBIT nodes.
{ config, lib, pkgs, ... }:
let
  cfg = config.services.orbit;
in {
  options.services.orbit = {
    secretFromGceMetadata = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Fetch ORBIT_SECRET from GCE instance metadata into tmpfs /run/orbit/secret.env (never stored in /nix/store).";
    };
    secretFile = lib.mkOption {
      type = lib.types.path;
      default = "/run/orbit/secret.env";
      description = "Runtime EnvironmentFile containing ORBIT_SECRET=...";
    };
    nixCacheUrl = lib.mkOption {
      type = lib.types.str;
      default = "https://storage.googleapis.com/world-wide-ram-nix-cache";
      description = "Signed Nix binary cache URL for atomic OtaWave closure switches.";
    };
  };

  config = {
    # Deterministic system store path name: /nix/store/<32-char>-nixos-system-<hostName>-orbit
    system.nixos.label = "orbit";
    system.stateVersion = "25.05";
    networking.domain = "wwram.net";

    # Zero-SSH planetary posture.
    services.openssh.enable = lib.mkForce false;

    # Stream service logs to GCP serial port 1 for zero-SSH observability.
    services.journald.settings.Journal = {
      ForwardToConsole = lib.mkDefault true;
      MaxLevelConsole = lib.mkDefault "info";
    };

    # Keep GCE images minimal and fast to boot.
    documentation.enable = false;
    documentation.nixos.enable = false;

    # Cryptographically pinned Nix binary cache trust (Ed25519 public key only).
    nix.settings = {
      experimental-features = [ "nix-command" "flakes" ];
      # Private GCS Nix cache is accessed strictly via ota.rs's ephemeral GCE Bearer proxy.
      substituters = [
        "https://cache.nixos.org"
      ];
      trusted-public-keys = [
        "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY="
        "world-wide-ram-1:+eH06VJBtV6PLUCivv2uRWpGs0zBV5gI6V2mAou7PpM="
      ];
      auto-optimise-store = true;
    };

    nix.gc = {
      automatic = true;
      dates = "daily";
      options = "--delete-older-than 3d";
    };

    # High-headroom kernel UDP buffers for zero-drop planetary delay-line circulation.
    boot.kernel.sysctl = {
      "net.core.rmem_max" = 4194304;
      "net.core.wmem_max" = 4194304;
      "net.core.rmem_default" = 1048576;
      "net.core.wmem_default" = 1048576;
      "net.core.netdev_max_backlog" = 4096;
    };

    networking.firewall.enable = true;

    # Fetch ORBIT_SECRET strictly into tmpfs (/run/orbit/secret.env, chmod 600) on GCE.
    systemd.services.orbit-fetch-secret = lib.mkIf cfg.secretFromGceMetadata {
      description = "Fetch ORBIT_SECRET from GCE metadata into tmpfs";
      after = [ "network-online.target" ];
      wants = [ "network-online.target" ];
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script = ''
        install -d -m 0700 /run/orbit
        SECRET=$(${pkgs.curl}/bin/curl -fsSL --retry 10 --retry-delay 1 \
          -H "Metadata-Flavor: Google" \
          "http://metadata.google.internal/computeMetadata/v1/instance/attributes/orbit-secret")
        umask 077
        printf 'ORBIT_SECRET=%s\n' "$SECRET" > /run/orbit/secret.env
        chmod 0600 /run/orbit/secret.env
      '';
    };
  };
}
