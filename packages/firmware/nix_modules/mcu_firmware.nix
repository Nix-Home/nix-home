# MCU firmware OTA deployment module.
#
# Consumed by the robot's host flake:
#
#   { ... } @ nixpkgs (or nixos): import this file with a crane-built updater package,
#   then set mcu_firmware.<board>.{ enable, firmware, ... } in the NixOS config.
#
# Per board this emits:
#   - an optional static network configuration for the USB-Ethernet interface the
#     board attaches to (mcu_firmware.<board>.interface), and
#   - a systemd oneshot service `mcu-firmware-<board>` that runs the updater until
#     the board is running exactly the firmware from `mcu_firmware.<board>.firmware`.
#
# Convergence semantics:
#   - exit 0 (board already reports the expected hash, or upload+verify succeeded)
#     -> the unit stops and stays stopped;
#   - any non-zero exit or timeout -> systemd restarts it after RestartSec until it
#     converges. A deploy that changes the firmware package changes ExecStart, so
#     nixos-rebuild re-runs the (previously dead) unit.
#   - optionally a timer (check_interval) re-runs the check periodically, covering
#     boards that fall into DFU mode after convergence (app hang -> watchdog).

updaterPackage:
{ config, lib, pkgs, ... }:

with lib;

let
  cfg = config.mcu_firmware;

  # One NetworkManager connection file per board that defines an interface.
  # Filter the boards first so that boards with `interface = null` never get a
  # connection-file thunk built (it would reference `interface.name`).
  nmConnections = mapAttrs (name: board: {
    name = name;
    file = ''
      [connection]
      id=mcu-firmware-${name}
      type=ethernet
      interface-name=${board.interface.name}
      autoconnect=true

      [ipv4]
      method=manual
      address1=${board.interface.address}

      [ipv6]
      method=ignore
    '';
  }) (filterAttrs (_: board: board.interface != null) cfg);
in
{
  options.mcu_firmware = mkOption {
    description = ''
      Firmware OTA update configuration, one entry per MCU board. Each enabled board
      gets a `mcu-firmware-<board>` systemd service that drives the host-side updater
      against the board's DFU/update endpoint (port 5000).
    '';
    type = types.attrsOf (types.submodule ({ name, ... }: {
      options = {
        enable = mkEnableOption "firmware OTA update for MCU board '${name}'";

        firmware = mkOption {
          description = ''
            The crane-built firmware package for this board. Its `$out/bin` must
            contain exactly one ELF (the app, linked into its final flash slot). The
            updater extracts the loadable image from that ELF at runtime and uses the
            same bytes for both hash verification and the upload payload.
          '';
          type = types.package;
        };

        device_address = mkOption {
          description = "IP address of the board (CDC-NCM gives it a fixed identity).";
          type = types.str;
          default = "11.11.11.2";
        };

        update_port = mkOption {
          description = "TCP port for the firmware update protocol (app and bootloader both listen here).";
          type = types.port;
          default = 5000;
        };

        interface = mkOption {
          description = ''
            Static configuration for the USB-Ethernet interface this board attaches
            to. `null` means the host manages that link itself (e.g. a shared static
            address already configured outside this module).
          '';
          type = types.nullOr (types.submodule {
            options = {
              name = mkOption {
                description = "Interface name as seen by the host (USB positions make these fragile — enumerate with `ip link` after plugging in).";
                type = types.str;
              };
              address = mkOption {
                description = "Address + prefix for the host side of the point-to-point link, e.g. \"11.11.11.1/24\".";
                type = types.str;
                default = "11.11.11.1/24";
              };
            };
          });
          default = null;
        };

        swd_recovery_hint = mkOption {
          description = ''
            Human-readable SWD recovery instructions (probes, pins, commands), logged
            to the journal by the updater when an update fails verification. Empty
            string disables it.
          '';
          type = types.str;
          default = "";
        };

        check_interval = mkOption {
          description = ''
            How often the updater re-checks the board *after* it has converged
            (e.g. "10min"). `null` (default) means no periodic check: the oneshot
            service only runs at boot and when a deploy changes the firmware. Without
            an interval, a board that hangs later in its life (watchdog fires -> DFU
            mode) would sit there until the next deploy or reboot. With an interval, a
            systemd timer re-runs the check periodically; a converged board costs one
            hash query per pass.
          '';
          type = types.nullOr types.str;
          default = null;
        };
      };
    }));
    default = { };
  };

  config = mkIf (cfg != { }) {
    networking.networkmanager.enable = true;

    environment.etc = mapAttrs' (name: conn: nameValuePair
      "NetworkManager/system-connections/mcu-firmware-${name}" {
        text = conn.file;
      }) nmConnections;

    systemd.services = mapAttrs' (name: board:
      nameValuePair "mcu-firmware-${name}" {
        description = "MCU firmware OTA updater for board '${name}'";
        wantedBy = [ "multi-user.target" ];
        wants = [ "network-online.target" ];
        after = [ "network-online.target" ];
        serviceConfig = {
          Type = "oneshot";
          # Retry the whole attempt (connect -> hash -> upload -> verify) until the
          # board converges. Disabled start-rate limiting so it truly retries forever.
          Restart = "on-failure";
          RestartSec = "30s";
          StartLimitIntervalSec = 0;
          TimeoutStartSec = 300;
          ExecStart = lib.concatStringsSep " " ([
            "${updaterPackage}/bin/mcu-firmware-updater"
            "--firmware ${board.firmware}/bin"
            "--address ${board.device_address}"
            "--port ${toString board.update_port}"
          ] ++ optional (board.swd_recovery_hint != "")
            ''--swd-recovery-hint "${board.swd_recovery_hint}"'');
        };
      }) (filterAttrs (_: board: board.enable) cfg);

    # Opt-in periodic re-check: covers the watchdog path (board hangs after
    # convergence -> IWDG reset -> DFU mode) that the boot/deploy trigger alone can't
    # see. A timer unit named after the service starts it (systemd convention).
    systemd.timers = mapAttrs' (name: board:
      nameValuePair "mcu-firmware-${name}" {
          description = "Periodic firmware convergence check for board '${name}'";
          wantedBy = [ "timers.target" ];
          timerConfig = {
            OnBootSec = "60s";
            OnUnitActiveSec = board.check_interval;
            AccuracySec = "1min";
          };
      }) (filterAttrs (_: board: board.enable && board.check_interval != null) cfg);
  };
}
