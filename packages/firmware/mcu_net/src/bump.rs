//! Minimal bump global allocator.
//!
//! embassy-net and defmt pull in `alloc` symbols, so a no_std binary needs *some*
//! `#[global_allocator]` even when nothing on the happy path allocates. A 4 KB bump
//! heap over SRAM is enough for the small one-shot allocations the stacks make
//! (e.g. smoltcp's socket metadata); if a design ever grows long-lived allocations,
//! swap this for a real allocator (defmt-rtt + weac/bumpalo etc.).

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;

pub struct BumpAlloc;

unsafe impl GlobalAlloc for BumpAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        const HEAP_SIZE: usize = 4096;
        static mut HEAP: [u8; HEAP_SIZE] = [0u8; HEAP_SIZE];
        static mut NEXT: usize = 0;

        let aligned = (NEXT + layout.align() - 1) & !(layout.align() - 1);
        if aligned + layout.size() > HEAP_SIZE {
            return core::ptr::null_mut();
        }
        NEXT = aligned + layout.size();
        NonNull::new_unchecked(HEAP.as_mut_ptr().add(aligned)).as_ptr()
    }

    // Bump: nothing is ever freed; a reset reclaims everything.
    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
}
