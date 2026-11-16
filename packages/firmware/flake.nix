{
  description = "MCU firmware workspace: network bootloader, application, OTA updater";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixos-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
    flake-utils.url = "github:numtide/flake-utils";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    { self, nixpkgs, rust-overlay, flake-utils, crane, ... }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        pkgs = import nixpkgs {
          inherit system;
          overlays = [ (import rust-overlay) ];
        };

        # The rust-std 1.87 store artifact carries a libstd CGU object with an
        # out-of-bounds .debug_info relocation; modern ld.bfd rejects it ("reloc
        # against `.debug_str': error 4") and lld crashes on it. Stripping
        # sections before reloc processing (ld -S) dodges it entirely. The
        # build-script and proc-macro link units ignore RUSTFLAGS and [build]/
        # [target] rustflags in cargo 1.87, so a cc/stdenv override is the only
        # other channel — but nixos-unstable's stdenv introspects `stdenv.cc.cc`
        # per package and rejects a wrapped cc. RUSTC_WRAPPER reaches every
        # cargo-driven rustc invocation (including build scripts), so add
        # -Wl,-S there for host units only; thumbv7em links go through
        # rust-lld per target spec and must not see it.
        # String-quoting note: this is a '' (indented) string, where ${ interpolates
        # (shebang below) but $$ does NOT collapse to $ (unlike "..." strings), and
        # a bare $ before anything other than { is literal. So the script uses "$@"
        # everywhere and no shell arrays — "$${args[@]}" would end up in the file
        # verbatim and bash would parse it as PID + "{args[@]}".
        rustc_wrap = pkgs.writeScriptBin "rustc" ''
          #!${pkgs.bash}/bin/bash -e
          # cargo invokes the wrapper as:  wrapper <rustc-program> <args...>
          # (the first argument is the resolved rustc, bare name or full path).
          rpath="$1"; shift
          for a in "$@"; do
            case "$a" in *thumbv7em*) exec "$rpath" "$@" ;; esac
          done
          exec "$rpath" "$@" -Clink-arg=-Wl,-S
        '';

        # Host + thumbv7em toolchain. Same shape as billy5's IntegrationBoard flake;
        # rust-lld does the cross linking, so no cross stdenv is needed anywhere.
        # Pinned (not `latest`): reproducible firmware builds, and probe-rs-tools 0.29.1
        # crashes (SIGSEGV in LLVM) when built with 1.99.x.
        createRustToolchain = p:
          p.rust-bin.stable."1.87.0".default.override {
            extensions = [ "rust-src" "rust-analyzer" "rustfmt" "clippy" ];
            targets = [ "x86_64-unknown-linux-gnu" "thumbv7em-none-eabihf" ];
          };

        craneLib = (crane.mkLib pkgs).overrideToolchain (createRustToolchain pkgs);

        # Cargo sources plus linker scripts (*.x — found by the cortex-m-rt build script).
        src = pkgs.lib.cleanSourceWith {
          src = ./.;
          name = "firmware-src";
          filter = path: _type:
            (pkgs.lib.match ".*x$" path) != null || craneLib.filterCargoSources path _type;
        };

        # Build one workspace crate for the MCU target and expose its binary as <name>.elf.
        # probe-rs flashes ELFs directly at their absolute link origin — no objcopy step.
        mcuPackage = name:
          let
            built = craneLib.buildPackage {
              inherit src;
              pname = "mcu-${name}";
              version = "0.1.0";
              strictDeps = true;
              doCheck = false;
              cargoExtraArgs = "--target thumbv7em-none-eabihf -p ${name}";
              # Host link fix (see rustc_wrap above); scalar attr ⇒ build-env var.
              RUSTC_WRAPPER = "${rustc_wrap}/bin/rustc";
            };
          in
          pkgs.runCommandLocal "mcu-${name}" { } ''
            mkdir -p $out/bin
            cp ${built}/bin/${name} $out/bin/${name}.elf
          '';

        # probe-rs built from crates via crane — same pattern billy5 uses (pinned).
        # `remote` feature: `probe-rs serve` + `--host/--token` client support. Used to
        # drive the SWD probe over SSH-tunneled websockets from a machine that has no
        # physical access to the probe (the probe sits on the robot's Pi).
        # Bound under a hyphen-free name: `inherit` can't take hyphenated identifiers.
        probe_rs = with pkgs;
          pkgs.callPackage (
            { ... }:
            craneLib.buildPackage rec {
              nativeBuildInputs = [ pkg-config ];
              buildInputs = [ udev ];
              src = pkgs.fetchCrate {
                pname = "probe-rs-tools";
                version = "0.29.1";
                sha256 = "sha256-HqVP2gQEaoYdGW8Q0XBhRGC4EEDvV9CCrvsmjMVrVqc=";
              };
              cargoLock = src + "/Cargo.lock";
              cargoToml = src + "/Cargo.toml";
              strictDeps = true;
              doCheck = false;
              cargoExtraArgs = "--features remote";
              RUSTC_WRAPPER = "${rustc_wrap}/bin/rustc";
            }) { };
      in
      {
        packages = let
          bootloader = mcuPackage "bootloader";
          firmware = mcuPackage "firmware";
        in {
          inherit bootloader firmware;
          default = bootloader;
          # The cross toolchain itself — usable directly: `nix shell .#rust --command cargo ...`
          rust = createRustToolchain pkgs;
          # Lives in `packages` (not a sibling output) so `nix build .#probe-rs` resolves.
          probe-rs = probe_rs;
        };

        devShells = with pkgs;
          let
            common = [ bashInteractive openssl pkg-config gdb (createRustToolchain pkgs) ];
            shellHook = ''
              export SHELL=${bashInteractive}/bin/bash
              # Host link fix (see rustc_wrap above): wrapper gets -Wl,-S on x86_64 units.
              export RUSTC_WRAPPER=${rustc_wrap}/bin/rustc
            '';
          in {
            # Day-to-day: build/test the workspace.
            default = mkShell { packages = common; inherit shellHook; };
            # Dev bench: adds probe-rs for SWD provisioning (slow to build — separate so it
            # never blocks a firmware build).
            with-probe-rs = mkShell { buildInputs = common ++ [ probe_rs ]; inherit shellHook; };
          };
      }
    );
}
