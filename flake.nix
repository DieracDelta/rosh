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
        let
          mkStatic =
            rustTarget: zigTarget: serverOnly:
            pkgs.callPackage ./package.nix {
              inherit serverOnly;
              cross = {
                inherit rustTarget zigTarget;
                zig = pkgs.zig;
                objcopy = "${pkgs.llvmPackages.bintools-unwrapped}/bin/llvm-objcopy";
              };
            };
          staticTargets = {
            x86_64 = {
              rust = "x86_64-unknown-linux-musl";
              zig = "x86_64-linux-musl";
            };
            aarch64 = {
              rust = "aarch64-unknown-linux-musl";
              zig = "aarch64-linux-musl";
            };
            riscv64 = {
              rust = "riscv64gc-unknown-linux-musl";
              zig = "riscv64-linux-musl";
            };
            armv7 = {
              rust = "armv7-unknown-linux-musleabihf";
              zig = "arm-linux-musleabihf";
            };
          };
          crossPkgs = nixpkgs.lib.concatMapAttrs (arch: t: {
            "static-${arch}" = mkStatic t.rust t.zig false;
            "static-server-${arch}" = mkStatic t.rust t.zig true;
          }) staticTargets;
          hostArch =
            if pkgs.stdenv.hostPlatform.isx86_64 then
              "x86_64"
            else if pkgs.stdenv.hostPlatform.isAarch64 then
              "aarch64"
            else
              null;
        in
        {
          default = pkgs.rosh;
          tiny = pkgs.callPackage ./package.nix { optimizeSize = true; };
        }
        // crossPkgs
        // nixpkgs.lib.optionalAttrs (pkgs.stdenv.hostPlatform.isLinux && hostArch != null) {
          static = crossPkgs."static-${hostArch}";
          static-server = crossPkgs."static-server-${hostArch}";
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
