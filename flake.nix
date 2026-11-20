{
  description = "A very basic flake";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs?ref=nixos-unstable";
    rust-overlay.url = "github:oxalica/rust-overlay";
    nhome-cli = {
      url = "./packages/nhome-cli";
      inputs = {
        nixpkgs.follows = "nixpkgs";
	rust-overlay.follows = "rust-overlay";
      };
    };
    # The MCU firmware flake (bootloader/app/updater/probe-rs) keeps its own
    # lock so consumers get identical drv hashes regardless of parent pins.
    firmware.url = "./packages/firmware";
    flake-utils.url  = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, nhome-cli, firmware, flake-utils, ... }: {
    rosify = ./packages/rosify_package;
    nix-modules = nhome-cli + "/nix_modules";
  } // flake-utils.lib.eachDefaultSystem (system:
  {
    packages = {
      nhome-cli = nhome-cli.packages.${system}.default;
      # MCU firmware artifacts (the ELFs are host-independent bytes; updater
      # and probe-rs are per-system host binaries).
      mcu-bootloader = firmware.packages.${system}.bootloader;
      mcu-app = firmware.packages.${system}.firmware;
      mcu-updater = firmware.packages.${system}.updater;
      probe-rs = firmware.packages.${system}.probe-rs;
    };
  });
}
