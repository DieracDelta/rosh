{
  description = "rosh: a mobile shell (mosh-style) in Rust";

  # To use rosh, add `overlays.default` to your nixpkgs' overlays: `pkgs.rosh`
  # is then built by your nixpkgs, with its Rust, and the input below is not
  # fetched. (`nixosModules.default` does the same from the system's pkgs.)
  # nixpkgs is here for working on rosh: `packages`, the dev shell, the
  # checks, all with its own Rust as well.
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-darwin"
        "x86_64-linux"
      ];
      perSystem =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              overlays = [ self.overlays.default ];
            }
          )
        );
    in
    {
      overlays.default = final: _prev: {
        rosh = final.callPackage ./package.nix { };
      };

      nixosModules.default = ./nixos-module.nix;

      # What the overlay gives, on this flake's nixpkgs.
      packages = perSystem (
        pkgs:
        {
          default = pkgs.rosh;
          tiny = pkgs.callPackage ./package.nix { optimizeSize = true; };
        }
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          static = pkgs.pkgsStatic.callPackage ./package.nix { optimizeSize = true; };
          static-server = pkgs.pkgsStatic.callPackage ./package.nix {
            optimizeSize = true;
            serverOnly = true;
          };
        }
      );

      # The toolchain rosh is built with, and what goes with it.
      devShells = perSystem (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ pkgs.rosh ];
          packages = [
            pkgs.clippy
            pkgs.rustfmt
            pkgs.git
            pkgs.openssh
          ];
          RUST_SRC_PATH = pkgs.rustPlatform.rustLibSrc;
        };
      });

      formatter = perSystem (pkgs: pkgs.nixfmt);

      checks = perSystem (
        pkgs:
        nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # The module evaluates and installs both programs, built by the
          # system's own nixpkgs.
          nixos-module =
            let
              system = pkgs.stdenv.hostPlatform.system;
              machine =
                extra:
                (nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    self.nixosModules.default
                    {
                      programs.rosh.enable = true;
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/null";
                        fsType = "ext4";
                      };
                      system.stateVersion = "25.05";
                    }
                    extra
                  ];
                }).config;
              cfg = machine { };
              vpnOnly = (machine { programs.rosh.firewallInterfaces = [ "tailscale0" ]; }).networking.firewall;
              ports = [
                {
                  from = 60001;
                  to = 60999;
                }
              ];
            in
            assert builtins.any (p: (p.pname or "") == "rosh") cfg.environment.systemPackages;
            assert cfg.networking.firewall.allowedUDPPortRanges == ports;
            assert vpnOnly.allowedUDPPortRanges == [ ];
            assert vpnOnly.interfaces.tailscale0.allowedUDPPortRanges == ports;
            pkgs.runCommand "rosh-nixos-module-check" { } "touch $out";
        }
      );
    };
}
