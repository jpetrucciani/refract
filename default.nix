{ pkgs ? import
  (fetchTarball {
    name = "jpetrucciani-2026-03-06";
    url = "https://github.com/jpetrucciani/nix/archive/2747da7206c6a736a3ec040b30e7e2b01ec02a40.tar.gz";
    sha256 = "08flih0r4kc9x3pqj48g9ybpvhkrmcq0lz184h1jfn0k65hybfz6";
  })
  { overlays = [ _rust ]; }
, _rust ? import
  (fetchTarball {
    name = "oxalica-2026-03-06";
    url = "https://github.com/oxalica/rust-overlay/archive/629bbb7f9d02787a54e28398b411da849246253b.tar.gz";
    sha256 = "1bfp6815dll8b9r5n3r55f9f9ayibm66w8nrzzyqd4bwhd2kvqlb";
  })
}:
let
  name = "refract";

  supportedTargets = [
    "x86_64-unknown-linux-musl"
    "aarch64-unknown-linux-musl"
  ];
  defaultTarget =
    if pkgs.stdenv.hostPlatform.isx86_64 then
      "x86_64-unknown-linux-musl"
    else if pkgs.stdenv.hostPlatform.isAarch64 then
      "aarch64-unknown-linux-musl"
    else
      throw "unsupported host platform for refract static builds: ${pkgs.stdenv.hostPlatform.system}";
  rust = pkgs.rust-bin.selectLatestNightlyWith (toolchain: toolchain.default.override {
    extensions = [ "rust-src" "rustc-dev" "rust-analyzer" ];
    targets = supportedTargets;
  });

  rustPlatform = pkgs.makeRustPlatform {
    cargo = rust;
    rustc = rust;
  };

  tools = with pkgs; {
    cli = [
      jfmt
    ];
    node = [ bun ];
    rust = [
      cargo-zigbuild
      rust
      pkg-config
    ];
    scripts = pkgs.lib.attrsets.attrValues scripts;
  };

  scripts = with pkgs; {
    build_static = writers.writeBashBin "build_static" ''
      target="''${1:-''${REFRACT_TARGET:-${defaultTarget}}}"

      case "$target" in
        x86_64-unknown-linux-musl|aarch64-unknown-linux-musl)
          ;;
        *)
          echo "unsupported target: $target" >&2
          echo "supported targets: ${builtins.concatStringsSep ", " supportedTargets}" >&2
          exit 1
          ;;
      esac

      if [ "$#" -gt 1 ]; then
        echo "usage: build_static [target]" >&2
        exit 1
      fi

      cargo zigbuild --release --target "$target"
    '';
  };
  paths = pkgs.lib.flatten [ (builtins.attrValues tools) ];
  env = pkgs.buildEnv {
    inherit name paths; buildInputs = paths;
  };
  bin = rustPlatform.buildRustPackage (finalAttrs: {
    pname = name;
    version = "0.0.0";
    src = pkgs.hax.filterSrc { path = ./.; };
    cargoLock.lockFile = ./Cargo.lock;
    auditable = false;
    nativeBuildInputs = with pkgs; [
      cargo-zigbuild
    ];
    buildPhase = ''
      export HOME=$(mktemp -d)
      cargo zigbuild --release --target ${defaultTarget}
    '';
    installPhase = ''
      mkdir -p $out/bin
      cp target/${defaultTarget}/release/${name} $out/bin/
    '';
  });
in
(env.overrideAttrs (_: {
  inherit name;
  NIXUP = "0.0.10";
})) // { inherit bin scripts; }
