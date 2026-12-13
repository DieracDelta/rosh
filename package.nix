# Built with the Rust of whichever nixpkgs calls it: `pkgs.callPackage
# ./package.nix { }`, which is what the flake's overlay does.
{
  lib,
  stdenv,
  runCommand,
  rustPlatform,
  optimizeSize ? false,
  serverOnly ? false,
  # Optional `{ rustTarget, zigTarget, zig, objcopy }` for cross-compiling
  # static musl binaries from any host using native rustc + `-Z build-std`.
  cross ? null,
}:
let
  binName = if serverOnly then "rosh-server" else "rosh";
  isTiny = optimizeSize || cross != null;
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
  crossEnvVar =
    if cross == null then
      ""
    else
      "CARGO_TARGET_${lib.toUpper (builtins.replaceStrings [ "-" ] [ "_" ] cross.rustTarget)}_LINKER";
in
rustPlatform.buildRustPackage (
  {
    pname = binName;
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
      mainProgram = binName;
    };
  }
  // (
    if cross != null then
      {
        cargoDeps = vendorWithStd;
        RUSTC_BOOTSTRAP = 1;
        __CARGO_TESTS_ONLY_SRC_ROOT = rustPlatform.rustLibSrc;
        doCheck = false;
        dontFixup = true;
        buildPhase = ''
          runHook preBuild
          export ZIG_GLOBAL_CACHE_DIR="$TMPDIR/zig-cache"
          export ZIG_LOCAL_CACHE_DIR="$TMPDIR/zig-cache"
          mkdir -p "$ZIG_GLOBAL_CACHE_DIR" "$TMPDIR/bin"
          cat > "$TMPDIR/bin/zig-cc" <<'EOF'
          #!${stdenv.shell}
          out=()
          for a in "$@"; do
            case "$a" in
              -Wl,--fix-cortex-a53-843419) ;;
              *) out+=("$a") ;;
            esac
          done
          exec ${cross.zig}/bin/zig cc -target ${cross.zigTarget} "''${out[@]}"
          EOF
          chmod +x "$TMPDIR/bin/zig-cc"
          export ${crossEnvVar}="$TMPDIR/bin/zig-cc"
          export RUSTFLAGS="-Zunstable-options -Cpanic=immediate-abort -C force-unwind-tables=no -C link-self-contained=no -C target-feature=+crt-static -C relocation-model=static"
          cargo build --offline -j "$NIX_BUILD_CORES" \
            --profile tiny \
            --target ${cross.rustTarget} \
            -Z build-std=std,panic_abort \
            -Z build-std-features=optimize_for_size \
            --bin ${binName}
          runHook postBuild
        '';
        installPhase = ''
          runHook preInstall
          mkdir -p "$out/bin"
          cp "target/${cross.rustTarget}/tiny/${binName}" "$out/bin/${binName}"
          chmod +x "$out/bin/${binName}"
          ${cross.objcopy} --strip-all \
            --remove-section=.eh_frame \
            --remove-section=.eh_frame_hdr \
            --remove-section=.comment \
            "$out/bin/${binName}"
          ${lib.optionalString (!serverOnly) ''ln -s rosh "$out/bin/rosh-server"''}
          runHook postInstall
        '';
      }
    else if isTiny then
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
          binName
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
            --remove-section=.comment "$out/bin/${binName}"
        '';
      }
    else
      {
        cargoLock.lockFile = ./Cargo.lock;
      }
  )
)
