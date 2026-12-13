# Built with the Rust of whichever nixpkgs calls it: `pkgs.callPackage
# ./package.nix { }`, which is what the flake's overlay does.
{
  lib,
  rustPlatform,
  optimizeSize ? false,
}:
rustPlatform.buildRustPackage {
  pname = "rosh";
  version = "0.1.0";
  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.lock
      ./Cargo.toml
      ./src
      ./tests
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;
  buildType = if optimizeSize then "tiny" else "release";
  RUSTFLAGS = lib.optionalString optimizeSize "-C force-unwind-tables=no";
  stripAllList = lib.optionals optimizeSize [ "bin" ];
  # `panic = "abort"` in the `tiny` profile is incompatible with `cargo test`'s
  # unwind-based test harness; tests run under the default package build.
  doCheck = !optimizeSize;

  meta = {
    description = "Mobile shell with roaming and local echo prediction (mosh rewrite in Rust)";
    license = lib.licenses.gpl3Plus;
    mainProgram = "rosh";
  };
}
