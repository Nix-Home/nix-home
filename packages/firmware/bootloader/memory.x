/* Bootloader: the first 112K of flash (pages 0-55). Single-slot layout — the
 * application links at 0x0801_E000 (see firmware's memory.x) and uploads are written
 * into that slot directly; there is no separate DFU staging region.
 *
 * This file is `INCLUDE`d by the cortex-m-rt `link.x` template (see build.rs) which
 * provides the SECTIONS; this block pins the regions. */
MEMORY
{
    FLASH : ORIGIN = 0x08000000, LENGTH = 112K
    RAM   : ORIGIN = 0x20000000, LENGTH = 40K
}
