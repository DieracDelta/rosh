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

          formatter = pkgs.nixfmt-rfc-style;
        };
    };
}
