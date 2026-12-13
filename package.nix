# Built with the Rust of whichever nixpkgs calls it: `pkgs.callPackage
# ./package.nix { }`, which is what the flake's overlay does.
{
  lib,
  stdenv,
  runCommand,
  rustPlatform,
  optimizeSize ? false,
  serverOnly ? false,
}:
let
  appVendor = rustPlatform.importCargoLock {
    lockFile = ./Cargo.lock;
  };
  stdVendor = rustPlatform.importCargoLock {
    lockFile = "${rustPlatform.rustLibSrc}/Cargo.lock";
  };
  vendorWithStd = runCommand "cargo-vendor-dir" { } ''
    mkdir -p "$out"
    for p in ${appVendor}/*; do
      ln -s "$p" "$out/$(basename "$p")"
    done
    for p in ${stdVendor}/*; do
      base="$(basename "$p")"
      [ -e "$out/$base" ] || ln -s "$p" "$out/$base"
    done
    cp -r ${appVendor}/.cargo "$out/.cargo"
  '';
in
rustPlatform.buildRustPackage (
  {
    pname = if serverOnly then "rosh-server" else "rosh";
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

    meta = {
      description = "Mobile shell with roaming and local echo prediction (mosh rewrite in Rust)";
      license = lib.licenses.gpl3Plus;
      mainProgram = if serverOnly then "rosh-server" else "rosh";
    };
  }
  // (
    if optimizeSize then
      {
        cargoDeps = vendorWithStd;
        buildType = "tiny";
        RUSTC_BOOTSTRAP = 1;
        __CARGO_TESTS_ONLY_SRC_ROOT = rustPlatform.rustLibSrc;
        cargoBuildFlags = [
          "-Z"
          "build-std=std,panic_abort"
          "-Z"
          "build-std-features=optimize_for_size"
          "--bin"
          (if serverOnly then "rosh-server" else "rosh")
        ];
        RUSTFLAGS =
          "-Zunstable-options -Cpanic=immediate-abort -C force-unwind-tables=no"
          + lib.optionalString stdenv.hostPlatform.isStatic " -C relocation-model=static";
        stripAllList = [ "bin" ];
        # `panic = "immediate-abort"` drops unwind/backtrace machinery, which is
        # incompatible with `cargo test`; tests run under the default build.
        doCheck = false;
        postInstall = lib.optionalString (!serverOnly) ''
          ln -s rosh "$out/bin/rosh-server"
        '';
        postFixup = lib.optionalString stdenv.hostPlatform.isElf ''
          "$OBJCOPY" --remove-section=.eh_frame --remove-section=.eh_frame_hdr \
            "$out/bin/${if serverOnly then "rosh-server" else "rosh"}"
        '';
      }
    else
      {
        cargoLock.lockFile = ./Cargo.lock;
      }
  )
)
