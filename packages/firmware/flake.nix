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

        # Host + thumbv7em toolchain. Same shape as billy5's IntegrationBoard flake;
        # rust-lld does the cross linking, so no cross stdenv is needed anywhere.
        # Pinned (not `latest`): reproducible firmware builds. 1.99.1 verified:
        # its x86_64 rust-std links cleanly (the malformed-debug-reloc problem was
        # specific to the 1.87.0 store artifact) and probe-rs-tools 0.29.1 compiles.
        createRustToolchain = p:
          p.rust-bin.stable."1.99.1".default.override {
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
            }) { };
      in
      {
        packages = let
          bootloader = mcuPackage "bootloader";
          firmware = mcuPackage "firmware";
          # Host-side updater: runs on the robot, so it is built for THIS system —
          # the flake is consumed from billy5's aarch64 Pi flake, where this same
          # expression yields an aarch64 binary. No --target => native host build.
          updater = craneLib.buildPackage {
            inherit src;
            pname = "mcu-firmware-updater";
            version = "0.1.0";
            strictDeps = true;
            doCheck = true; # elf.rs unit tests are host-target and cheap
            cargoExtraArgs = "--package mcu-firmware-updater";
          };
        in {
          inherit bootloader firmware updater;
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
