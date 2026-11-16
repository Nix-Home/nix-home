/* Linker script passed AFTER link.x (see build.rs).
 *
 * By the time this SECTIONS command is processed, link.x has already placed
 * .text/.rodata and .data (`> RAM AT> FLASH`), so the load-address expression
 * below is fully determined. `__fw_image_end` is the end of the image's
 * flash-resident bytes: the last section with a flash load area is .data, so
 * image end = LMA(.data) + SIZEOF(.data).
 *
 * Consumers: firmware/src/main.rs (self-hash upper bound) and the host
 * updater (PT_LOAD extraction span) — both must agree byte-for-byte.
 */
SECTIONS
{
  __fw_image_end = LOADADDR(.data) + SIZEOF(.data);
}
