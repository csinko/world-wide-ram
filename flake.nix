{
  description = "ORBIT — Zero-RAM Planetary Delay-Line Computer (Nix packages, NixOS module & OCI image)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in {
      packages = forAllSystems (pkgs:
        let
          orbitBins = pkgs.rustPlatform.buildRustPackage {
            pname = "orbit";
            version = "0.1.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
          };

          missionControl = pkgs.stdenvNoCC.mkDerivation {
            pname = "orbit-mission-control";
            version = "0.1.0";
            src = ./mission-control;
            installPhase = ''
              mkdir -p $out/share/mission-control $out/bin
              cp server.mjs index.html $out/share/mission-control/
              cat > $out/bin/orbit-mission-control <<EOF
              #!${pkgs.runtimeShell}
              exec ${pkgs.nodejs}/bin/node $out/share/mission-control/server.mjs "\$@"
              EOF
              chmod +x $out/bin/orbit-mission-control
            '';
          };
        in {
          default = orbitBins;
          orbit = orbitBins;
          mission-control = missionControl;
        } // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
          mission-control-image = pkgs.dockerTools.buildLayeredImage {
            name = "ghcr.io/orbit-aoc/mission-control";
            tag = "latest";
            contents = [ missionControl pkgs.nodejs pkgs.cacert ];
            config = {
              Cmd = [ "/bin/orbit-mission-control" ];
              ExposedPorts = {
                "8080/tcp" = {};
                "9900/udp" = {};
              };
            };
          };
        }
      );

      # Declarative NixOS module for deploying eternal stateless reflectors on global VPSes
      nixosModules.reflector = { config, lib, pkgs, ... }:
        let
          cfg = config.services.orbit-reflector;
          orbitPkg = self.packages.${pkgs.system}.orbit;
        in {
          options.services.orbit-reflector = {
            enable = lib.mkEnableOption "ORBIT eternal source-routed stateless UDP reflector";
            port = lib.mkOption { type = lib.types.port; default = 9101; };
            region = lib.mkOption { type = lib.types.str; default = "frankfurt"; };
            regionId = lib.mkOption { type = lib.types.int; default = 1; };
            telemetry = lib.mkOption { type = lib.types.nullOr lib.types.str; default = null; };
            secretFile = lib.mkOption {
              type = lib.types.path;
              description = "Path to env file containing ORBIT_SECRET=...";
            };
          };

          config = lib.mkIf cfg.enable {
            networking.firewall.allowedUDPPorts = [ cfg.port ];
            systemd.services.orbit-reflector = {
              description = "ORBIT Eternal Stateless Reflector (${cfg.region})";
              after = [ "network-online.target" ];
              wants = [ "network-online.target" ];
              wantedBy = [ "multi-user.target" ];
              serviceConfig = {
                DynamicUser = true;
                EnvironmentFile = cfg.secretFile;
                MemoryMax = "16M";
                Restart = "always";
                RestartSec = "1s";
                ExecStart = lib.concatStringsSep " " ([
                  "${orbitPkg}/bin/orbit-reflector"
                  "--bind 0.0.0.0:${toString cfg.port}"
                  "--region ${cfg.region}"
                  "--region-id ${toString cfg.regionId}"
                ] ++ lib.optional (cfg.telemetry != null) "--telemetry ${cfg.telemetry}");
              };
            };
          };
        };

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            rustc
            cargo
            gcc
            nodejs
            opentofu
            kubectl
          ];
        };
      });
    };
}
