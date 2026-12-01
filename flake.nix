{
  description = "rosh: a mobile shell (mosh-style) in Rust";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    oxalica-overlay.url = "github:oxalica/rust-overlay";
    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };
  };

  outputs =
    inputs@{ flake-parts, ... }:
    flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [
        "aarch64-darwin"
        "aarch64-linux"
        "x86_64-darwin"
        "x86_64-linux"
      ];

      flake = {
        nixosModules.default = import ./nixos-module.nix inputs.self;
        overlays.default = final: _prev: {
          rosh = inputs.self.packages.${final.stdenv.hostPlatform.system}.default;
        };
      };

      perSystem =
        { system, ... }:
        let
          pkgs = import inputs.nixpkgs {
            inherit system;
            overlays = [ inputs.oxalica-overlay.overlays.default ];
          };
          rust = pkgs.rust-bin.stable.latest.minimal.override {
            extensions = [
              "clippy"
              "rust-src"
              "rustfmt"
            ];
          };
        in
        {
          packages.default = pkgs.callPackage ./package.nix {
            inherit rust;
          };

          devShells.default = pkgs.mkShell {
            packages = [
              rust
              pkgs.git
              pkgs.openssh
            ];
            RUST_SRC_PATH = "${rust}/lib/rustlib/src/rust/library";
          };

          formatter = pkgs.nixfmt;

          checks = pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            # The module evaluates and installs both programs.
            nixos-module =
              let
                machine = inputs.nixpkgs.lib.nixosSystem {
                  inherit system;
                  modules = [
                    inputs.self.nixosModules.default
                    {
                      programs.rosh.enable = true;
                      boot.loader.grub.enable = false;
                      fileSystems."/" = {
                        device = "/dev/null";
                        fsType = "ext4";
                      };
                      system.stateVersion = "25.05";
                    }
                  ];
                };
                cfg = machine.config;
              in
              assert builtins.elem inputs.self.packages.${system}.default cfg.environment.systemPackages;
              assert
                cfg.networking.firewall.allowedUDPPortRanges == [
                  {
                    from = 60001;
                    to = 60999;
                  }
                ];
              let
                vpnOnly =
                  (inputs.nixpkgs.lib.nixosSystem {
                    inherit system;
                    modules = [
                      inputs.self.nixosModules.default
                      {
                        programs.rosh.enable = true;
                        programs.rosh.firewallInterfaces = [ "tailscale0" ];
                        boot.loader.grub.enable = false;
                        fileSystems."/" = {
                          device = "/dev/null";
                          fsType = "ext4";
                        };
                        system.stateVersion = "25.05";
                      }
                    ];
                  }).config.networking.firewall;
              in
              assert vpnOnly.allowedUDPPortRanges == [ ];
              assert
                vpnOnly.interfaces.tailscale0.allowedUDPPortRanges == [
                  {
                    from = 60001;
                    to = 60999;
                  }
                ];
              pkgs.runCommand "rosh-nixos-module-check" { } "touch $out";
          };
        };
    };
}
