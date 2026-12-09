# Built with the Rust of whichever nixpkgs calls it: `pkgs.callPackage
# ./package.nix { }`, which is what the flake's overlay does.
{
  lib,
  rustPlatform,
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

  meta = {
    description = "Mobile shell with roaming and local echo prediction (mosh rewrite in Rust)";
    license = lib.licenses.gpl3Plus;
    mainProgram = "rosh";
  };
}
