{
  description = "ORBIT — 100% Declarative NixOS Zero-RAM Planetary Delay-Line Computer";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      mkOrbitPkgs = pkgs: rec {
        orbit = pkgs.rustPlatform.buildRustPackage {
          pname = "orbit";
          version = "0.2.2";
          # Web and infrastructure edits should reuse the tested binaries.
          src = pkgs.lib.fileset.toSource {
            root = ./.;
            fileset = pkgs.lib.fileset.unions [
              ./Cargo.toml ./Cargo.lock ./rustfmt.toml ./crates
              ./examples/parallel_trees.orb ./puzzles/day1_p1.orb ./puzzles/day3_p2.orb
            ];
          };
          cargoLock.lockFile = ./Cargo.lock;
          RUSTFLAGS = "-D warnings";
          nativeCheckInputs = [ pkgs.curl pkgs.rustfmt ];
          cargoTestFlags = [ "--workspace" ];
          preCheck = "cargo fmt --all -- --check";
          postCheck = "cargo check --offline -p orbit-proto --no-default-features";
        };

        # Strictly ZERO HTML/RFC/man files in Iowa's /nix/store closure!
        mission-control = pkgs.stdenvNoCC.mkDerivation {
          pname = "orbit-mission-control";
          version = "0.2.2";
          src = pkgs.lib.fileset.toSource {
            root = ./mission-control;
            fileset = ./mission-control/server.mjs;
          };
          installPhase = ''
            mkdir -p $out/share/mission-control $out/bin
            cp server.mjs $out/share/mission-control/
            cat > $out/bin/orbit-mission-control <<EOF
            #!${pkgs.runtimeShell}
            exec ${pkgs.nodejs_22}/bin/node $out/share/mission-control/server.mjs "\$@"
            EOF
            chmod +x $out/bin/orbit-mission-control
          '';
        };
      };

      linuxPkgs = nixpkgs.legacyPackages.x86_64-linux;
      linuxOrbit = mkOrbitPkgs linuxPkgs;

      # Base GCE module shared by all 4 NixOS planetary nodes.
      gceBaseModule = { modulesPath, ... }: {
        imports = [ "${modulesPath}/virtualisation/google-compute-image.nix" ];
        virtualisation.googleComputeImage.compressionLevel = 6;
      };

      mkHost = hostModules: nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        specialArgs = {
          orbitPkg = linuxOrbit.orbit;
          missionControlPkg = linuxOrbit.mission-control;
        };
        modules = [
          gceBaseModule
          ./nix/modules/common.nix
        ] ++ hostModules;
      };
    in {
      packages = forAllSystems (pkgs:
        let
          o = mkOrbitPkgs pkgs;
        in {
          default = o.orbit;
          inherit (o) orbit mission-control;
        } // pkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.system == "x86_64-linux") {
          test = import ./nix/tests/regression.nix {
            inherit pkgs;
            inherit (o) orbit mission-control;
          };

          mission-control-image = pkgs.dockerTools.buildLayeredImage {
            name = "ghcr.io/orbit-aoc/mission-control";
            tag = "latest";
            contents = [ o.mission-control pkgs.nodejs_22 pkgs.cacert ];
            config = {
              Cmd = [ "/bin/orbit-mission-control" ];
              ExposedPorts = {
                "8080/tcp" = {};
                "9900/udp" = {};
              };
            };
          };

          # Ready-to-import NixOS GCE custom images (.raw.tar.gz) for all 4 continents!
          gce-iowa = self.nixosConfigurations.iowa.config.system.build.googleComputeImage;
          gce-frankfurt = self.nixosConfigurations.frankfurt.config.system.build.googleComputeImage;
          gce-tokyo = self.nixosConfigurations.tokyo.config.system.build.googleComputeImage;
          gce-sydney = self.nixosConfigurations.sydney.config.system.build.googleComputeImage;
        }
      );

      nixosConfigurations = {
        iowa = mkHost [
          ./nix/modules/iowa.nix
          { services.orbit.iowa.enable = true; }
        ];
        frankfurt = mkHost [
          ./nix/modules/reflector.nix
          {
            services.orbit.reflector = {
              enable = true;
              region = "frankfurt";
              regionId = 1;
              port = 9101;
              telemetry = "10.128.0.10:9900";
            };
          }
        ];
        tokyo = mkHost [
          ./nix/modules/reflector.nix
          {
            services.orbit.reflector = {
              enable = true;
              region = "tokyo";
              regionId = 2;
              port = 9102;
              telemetry = "10.128.0.10:9900";
            };
          }
        ];
        sydney = mkHost [
          ./nix/modules/reflector.nix
          {
            services.orbit.reflector = {
              enable = true;
              region = "sydney";
              regionId = 3;
              port = 9103;
              telemetry = "10.128.0.10:9900";
            };
          }
        ];
      };

      # Reusable NixOS modules
      nixosModules = {
        common = ./nix/modules/common.nix;
        iowa = ./nix/modules/iowa.nix;
        reflector = ./nix/modules/reflector.nix;
      };

      checks.x86_64-linux = {
        regression = self.packages.x86_64-linux.test;
        planetary-vm-test = import ./nix/tests/planetary.nix {
          pkgs = linuxPkgs;
          orbitPkg = linuxOrbit.orbit;
          missionControlPkg = linuxOrbit.mission-control;
          repoSrc = ./.;
        };
      };

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            rustc
            cargo
            gcc
            nodejs_22
            opentofu
            google-cloud-sdk
            mandoc
          ];
        };
      });
    };
}
