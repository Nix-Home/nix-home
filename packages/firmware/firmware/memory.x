/* Application slot of the single-slot OTA layout (see .opencode/plans/mcu-ota-firmware.md
   §4): ORIGIN 0x0801E000 is the app's ONLY link origin AND the upload target, so there
   is no other memory.x variant to choose. Pages 60-127 of the F303's 256 KB flash. */
MEMORY
{
  FLASH : ORIGIN = 0x0801E000, LENGTH = 136K
  RAM   : ORIGIN = 0x20000000, LENGTH = 40K
}

/* Keystone symbol: the end of this image's flash-resident bytes.
 *
 * The host updater extracts [ACTIVE_ORIGIN, __fw_image_end) from the ELF's PT_LOAD
 * segments (placed at their LMA) — that byte span is both the expected SHA-256 input
 * and the upload payload; the application self-hashes the exact same span (see
 * main.rs). `.data` (`> RAM AT> FLASH`) is the last section with a load area in flash,
 * so its LMA end is the image end.
 *
 * The symbol itself lives in fw_end.x, passed to the linker AFTER link.x (see
 * build.rs) so the expression is evaluated once `.data` is placed: rust-lld does
 * not implement GNU ld's `INSERT AFTER <section>` placement syntax. */
