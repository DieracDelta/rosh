{
  lib,
  makeRustPlatform,
  removeReferencesTo,
  rust,
}:
let
  rustPlatform = makeRustPlatform {
    cargo = rust;
    rustc = rust;
  };
in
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

  nativeBuildInputs = [ removeReferencesTo ];
  postFixup = ''
    for b in $out/bin/*; do
      remove-references-to -t ${rust} "$b"
    done
  '';

  meta = {
    description = "Mobile shell with roaming and local echo prediction (mosh rewrite in Rust)";
    license = lib.licenses.gpl3Plus;
    mainProgram = "rosh";
  };
}
