#![no_std]
#![no_main]

//! Network bootloader for the STM32F303VCTx integration board.
//!
//! Flash layout (see `.opencode/plans/mcu-ota-firmware.md` in the nix-home repo):
//!
//! ```text
//! 0x0800_0000  112K  this bootloader                  (pages 0-55)
//! 0x0801_C000   8K   BootState block                  (pages 56-59)
//! 0x0801_E000  136K  ACTIVE slot — the app's only link origin AND the upload target
//!                                                          (pages 60-127)
//! ```
//!
//! Boot: verify the ACTIVE image against `BootState` (SHA-256) and jump. Any failure
//! falls into DFU mode, which serves the update protocol over USB CDC-NCM TCP on port
//! 5000 — the safe harbor where the board is always reachable.
//!
//! Watchdog: right before jumping, the bootloader unleashes the IWDG (~16 s). It
//! cannot be stopped again; the app must pet it at least every ~10 s. If the app
//! hangs, the watchdog resets the chip, this bootloader sees the IWDG reset flag and
//! goes to DFU instead of re-jumping. The host notices (`Hash { dfu_active: true }`)
//! and either sends `Reboot` (image still valid → back into the app) or uploads anew.

use {defmt_rtt as _, panic_probe as _};

use core::net::Ipv4Addr;

use embassy_executor::Spawner;
use embassy_stm32::flash::{Blocking, Flash, MAX_ERASE_SIZE};
use embassy_stm32::{bind_interrupts, peripherals, time::mhz, usb, Config};
// The network stack and defmt pull in `alloc` symbols, so a global allocator is
// required even though nothing on the happy path allocates. This is a bump allocator
// over 4 KB of SRAM: the bootloader either commits (and resets) or idles in DFU mode,
// so no long-lived allocations outgrow it. Swap for a real allocator if that changes.
#[global_allocator]
static ALLOC: BumpAlloc = BumpAlloc;

use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;

struct BumpAlloc;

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

    // Bump: nothing is ever freed; the reset after commit reclaims everything.
    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
}
use firmware_update_messages::{
    BootState, BOOT_STATE_MAGIC, FLAG_ACTIVE_VALID, MAX_IMAGE_SIZE, Reason, Request, Response,
    UPDATE_PORT,
};
use mcu_net::cdc_ncm::CdcNcm;
use mcu_net::net::{self, NetConfig};
use mcu_net::tcp::FramedConn;
use mcu_net::{uid, MTU};
use sha2::{Digest, Sha256};
use static_cell::StaticCell;

// --- Flash layout (offsets relative to flash start 0x0800_0000) ---------------
// Single-slot layout (measured: a ~95 KB bootloader + a ~105 KB app do not fit an
// A/B pair on the 256 KB chip): uploads write DIRECTLY into the ACTIVE slot.

const STATE_OFF: u32 = 0x1C_000; // pages 56-59
const ACTIVE_OFF: u32 = 0x1E_000; // pages 60-127 — the application's link origin
pub const ACTIVE_ADDR: u32 = 0x0800_0000 + ACTIVE_OFF;
const PAGE_SIZE: usize = MAX_ERASE_SIZE as usize; // 2048 on the F303
const RAM_START: u32 = 0x2000_0000;
const RAM_END: u32 = 0x2000_AFFF; // inclusive

/// IWDG timeout unleashed right before jumping to the app. The watchdog cannot be
/// disabled once started, so a hung app resets into DFU mode instead of wedging.
/// The app must pet it at least every ~10 s (LSI drifts ±15% around 32 kHz).
const IWDG_TIMEOUT_US: u32 = 16_000_000;

/// Sample and clear the IWDG reset flag (RCC->CSR bit 29) of the *previous* boot.
/// Must run before `embassy_stm32::init` — RCC clock (re)initialisation clears the
/// reset-flag group, which would hide a watchdog reset from us.
fn iwdg_reset_occurred() -> bool {
    const RCC_CSR: *mut u32 = 0x4002_1024 as *mut u32;
    const IWDGRSTF: u32 = 1 << 29;
    unsafe {
        let csr = core::ptr::read_volatile(RCC_CSR);
        core::ptr::write_volatile(RCC_CSR, csr | IWDGRSTF); // write-1-clears
        csr & IWDGRSTF != 0
    }
}

bind_interrupts!(
    struct Irqs {
        USB_LP_CAN_RX0 => usb::InterruptHandler<peripherals::USB>;
    }
);

// --- Boot decision --------------------------------------------------------------

fn load_state() -> BootState {
    BootState::read_from(0x0800_0000 + STATE_OFF)
}

fn sha256_of_flash(addr: u32, len: u32) -> [u8; 32] {
    let data = unsafe { core::slice::from_raw_parts(addr as *const u8, len as usize) };
    let mut hasher = Sha256::new();
    for chunk in data.chunks(1024) {
        hasher.update(chunk);
    }
    hasher.finalize().into()
}

/// Vector-table sanity for the stateless (blank/garbage BootState) path: initial SP in
/// SRAM, reset vector thumb-coded and inside the ACTIVE span.
fn app_vectors_ok() -> bool {
    let sp = unsafe { core::ptr::read_volatile(ACTIVE_ADDR as *const u32) };
    let reset = unsafe { core::ptr::read_volatile((ACTIVE_ADDR + 4) as *const u32) };
    (sp & 1) == 0
        && sp >= RAM_START
        && sp <= RAM_END
        && (reset & 1) == 1
        && reset >= ACTIVE_ADDR
        && reset < ACTIVE_ADDR + MAX_IMAGE_SIZE
}

enum BootAction {
    Jump,
    Dfu,
}

fn decide(iwdg_reset: bool) -> BootAction {
    let state = load_state();

    if iwdg_reset {
        // The previous run ended in a watchdog reset: the app was up, then hung (or
        // crashed hard enough to stop petting). Don't re-jump into it — go to DFU and
        // let the host decide (Reboot if the image is still valid, upload if not).
        return BootAction::Dfu;
    }

    if state.update_pending() {
        return BootAction::Dfu; // the app staged an update and reset
    }

    if state.is_active_valid() {
        let len = state.image_len;
        if len > 0 && len <= MAX_IMAGE_SIZE && sha256_of_flash(ACTIVE_ADDR, len) == state.active_hash {
            return BootAction::Jump;
        }
        // Corrupt or mismatched image — self-heal via DFU.
        return BootAction::Dfu;
    }

    // Blank/garbage state: trust the vector table; the app self-registers on first boot.
    if app_vectors_ok() {
        BootAction::Jump
    } else {
        BootAction::Dfu
    }
}

/// Jump to the application at `ACTIVE_ADDR`: point VTOR at its vector table, switch MSP,
/// branch to its reset handler.
fn jump_to_app() -> ! {
    let sp = unsafe { core::ptr::read_volatile(ACTIVE_ADDR as *const u32) };
    let entry = unsafe { core::ptr::read_volatile((ACTIVE_ADDR + 4) as *const u32) };

    debug_assert_eq!(sp & 1, 0);

    unsafe {
        // Clear all NVIC pendings and disable everything (core space — no PAC needed).
        const NVIC_ICER: *mut u32 = 0xE000_E180 as *mut u32;
        const NVIC_ICPR: *mut u32 = 0xE000_E340 as *mut u32;
        for i in 0..8usize {
            core::ptr::write_volatile(NVIC_ICER.add(i), 0xFFFF_FFFF);
            core::ptr::write_volatile(NVIC_ICPR.add(i), 0xFFFF_FFFF);
        }
        // Clear EXTI line mappings (a previous firmware may have armed lines the app
        // reconfigures on init).
        const SYSCFG_EXTICR1: *mut u32 = 0x4000_00C0 as *mut u32;
        const SYSCFG_EXTICR2: *mut u32 = 0x4000_00D0 as *mut u32;
        core::ptr::write_volatile(SYSCFG_EXTICR1, 0);
        core::ptr::write_volatile(SYSCFG_EXTICR2, 0);

        // Point the vector table at the app (ACTIVE_ADDR is word-aligned as required).
        const SCB_VTOR: *mut u32 = 0xE000_ED08 as *mut u32;
        core::ptr::write_volatile(SCB_VTOR, ACTIVE_ADDR);
        cortex_m::interrupt::disable();

        let entry_fn: unsafe extern "C" fn() = core::mem::transmute(entry);
        core::arch::asm!("msr msp, {0}", in(reg) sp);
        entry_fn();
    }

    loop {}
}

// --- DFU mode --------------------------------------------------------------------

#[derive(Debug)]
enum DfuError {
    Net(mcu_net::tcp::Error),
    /// Unit variant on purpose: embassy-stm32's flash error type only implements
    /// `defmt::Format` for defmt 0.3 (which embassy-stm32 0.3 pins), so carrying it
    /// here would make it unprintable under this crate's defmt 1.x.
    Flash,
}

impl defmt::Format for DfuError {
    fn format(&self, f: defmt::Formatter<'_>) {
        match self {
            DfuError::Net(e) => defmt::write!(f, "net: {}", e),
            DfuError::Flash => defmt::write!(f, "flash error"),
        }
    }
}

impl From<mcu_net::tcp::Error> for DfuError {
    fn from(e: mcu_net::tcp::Error) -> Self {
        DfuError::Net(e)
    }
}

impl From<embassy_stm32::flash::Error> for DfuError {
    fn from(_e: embassy_stm32::flash::Error) -> Self {
        DfuError::Flash
    }
}

/// One host connection: serve Hash/Reboot/Upload/Switch until the peer goes away or a
/// commit succeeds. Uploads write into ACTIVE directly; `pending` holds the received
/// image's (sha256, len) until Switch commits it, so the host's single-pass flow
/// (Upload → Switch) runs over one TCP connection.
async fn dfu_session(conn: &mut FramedConn<'static>, flash: &mut Flash<'static, Blocking>) {
    let mut pending: Option<([u8; 32], u32)> = None; // (sha256, len) of the image in ACTIVE

    loop {
        let req = match conn.recv_msg::<Request>().await {
            Ok(r) => r,
            Err(_err) => {
                defmt::warn!("dfu: session ended (network error)");
                return;
            }
        };

        match req {
            Request::Hash => {
                // With a valid image recorded, report it — the host compares against
                // the hash it computed from its own copy of the firmware. `dfu_active`
                // tells the host it is talking to the bootloader, so a *matching* hash
                // here means hang-recovery (send Reboot), not convergence.
                let state = load_state();
                let resp = if state.is_active_valid() {
                    Response::Hash {
                        hash: state.active_hash,
                        image_len: state.image_len,
                        dfu_active: true,
                    }
                } else {
                    Response::Failure(Reason::NoValidImage)
                };
                conn.send_msg(&resp).await.ok();
            }

            Request::Reboot => {
                // Host's hang-recovery path: reset back into the (presumably valid) app.
                defmt::info!("dfu: reboot requested");
                let _ = conn.send_msg(&Response::Ok).await;
                hard_reset();
            }

            Request::EnterUpdateMode { .. } => {
                // We are the bootloader — already in update mode. The host uploads directly.
                let _ = conn.send_msg(&Response::Failure(Reason::Unsupported)).await;
            }

            Request::Upload { total_size } => {
                if total_size == 0 || total_size > MAX_IMAGE_SIZE {
                    let _ = conn.send_msg(&Response::Failure(Reason::SizeExceeded)).await;
                    return;
                }
                match receive_image(conn, flash, total_size).await {
                    Ok((hash, len)) => {
                        defmt::info!("dfu: image received: len={}", len);
                        pending = Some((hash, len));
                        conn.send_msg(&Response::Ok).await.ok();
                    }
                    Err(err) => {
                        // DFU slot may be torn; state unchanged → re-uploading is the recovery.
                        defmt::warn!("dfu: upload aborted: {}", err);
                        return;
                    }
                }
            }

            Request::Switch { expected_hash } => match pending.take() {
                None => {
                    let _ = conn.send_msg(&Response::Failure(Reason::NoValidImage)).await;
                    return;
                }
                Some((hash, len)) => {
                    if hash != expected_hash {
                        defmt::warn!("dfu: switch rejected — hash mismatch");
                        let _ = conn.send_msg(&Response::Failure(Reason::HashMismatch)).await;
                        return;
                    }
                    match commit(flash, len, expected_hash) {
                        Ok(()) => {
                            defmt::info!("dfu: image committed — resetting into app");
                            let _ = conn.send_msg(&Response::Ok).await;
                            hard_reset();
                        }
                        Err(err) => {
                            // The state write failed: ACTIVE holds the new image but STATE
                            // still points at the old hash → next boot re-enters DFU.
                            // Recovery = retry the same pass.
                            defmt::error!("dfu: commit failed: {}", err);
                            let _ = conn.send_msg(&Response::Failure(Reason::FlashError)).await;
                            return;
                        }
                    }
                }
            },
        }
    }
}

/// Stream `total_size` bytes from the connection directly into the ACTIVE slot — each
/// page erased on first write (the old image is progressively destroyed, which is fine:
/// an interrupted upload just fails the next boot's hash verify and re-enters DFU).
/// Returns the running SHA-256 of what was received.
async fn receive_image(
    conn: &mut FramedConn<'static>,
    flash: &mut Flash<'static, Blocking>,
    total_size: u32,
) -> Result<([u8; 32], u32), DfuError> {
    let mut page = [0u8; PAGE_SIZE];
    let mut hasher = Sha256::new();

    let mut off: u32 = 0;
    while off < total_size {
        let page_off = ACTIVE_OFF + (off / PAGE_SIZE as u32) * PAGE_SIZE as u32;
        flash.blocking_erase(page_off, page_off + PAGE_SIZE as u32)?;

        let end = core::cmp::min(total_size, off + PAGE_SIZE as u32);
        let n = (end - off) as usize;
        let write_len = n - (n % 8); // a trailing partial double-word stays erased (0xFF)

        conn.read_exact_raw(&mut page[..write_len]).await?;
        hasher.update(&page[..write_len]);
        flash.blocking_write(page_off, &page[..write_len])?;
        off = end;
    }

    Ok((hasher.finalize().into(), total_size))
}

/// Write `BootState` after a verified upload. The image already sits in ACTIVE — the
/// upload wrote it there directly — so this final, single-block state commit is the only
/// step that makes it bootable. Any power loss before it re-enters DFU on next boot, and
/// re-running the same upload recovers.
fn commit(
    flash: &mut Flash<'static, Blocking>,
    len: u32,
    expected_hash: [u8; 32],
) -> Result<(), DfuError> {
    let state = BootState {
        magic: BOOT_STATE_MAGIC,
        flags: FLAG_ACTIVE_VALID, // UPDATE_PENDING cleared by omission
        image_len: len,
        active_hash: expected_hash,
    };
    flash.blocking_erase(STATE_OFF, STATE_OFF + PAGE_SIZE as u32)?;
    let mut bytes = [0xFFu8; 48];
    state.to_flash_bytes(&mut bytes);
    flash.blocking_write(STATE_OFF, &bytes)?;

    Ok(())
}

/// Reset the chip (RCC->AIR = key 0x5FA + SYSRESETREQ).
fn hard_reset() -> ! {
    unsafe {
        core::ptr::write_volatile(0x4000_0300 as *mut u32, 0x05FA_50FA);
    }
    loop {
        core::hint::black_box(())
    }
}

// --- main ------------------------------------------------------------------------

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    defmt::info!("bootloader starting");

    // Same clock tree as the application (billy5 convention for this board):
    // HSE 8 MHz bypassed → PLL ×9 → 72 MHz, USB from PLL1 (48 MHz).
    let mut config = Config::default();
    {
        use embassy_stm32::rcc::*;
        config.rcc.hse = Some(Hse {
            freq: mhz(8),
            mode: HseMode::Bypass,
        });
        config.rcc.pll = Some(Pll {
            src: PllSource::HSE,
            prediv: PllPreDiv::DIV1,
            mul: PllMul::MUL9,
        });
        config.rcc.sys = Sysclk::PLL1_P;
        config.rcc.ahb_pre = AHBPrescaler::DIV1;
        config.rcc.apb1_pre = APBPrescaler::DIV2;
        config.rcc.apb2_pre = APBPrescaler::DIV1;
        config.rcc.adc = AdcClockSource::Pll(AdcPllPrescaler::DIV1);
    }

    // Before any RCC init — clock setup clears the reset-flag group (see
    // `iwdg_reset_occurred`).
    let iwdg_reset = iwdg_reset_occurred();

    let p = embassy_stm32::init(config);

    match decide(iwdg_reset) {
        BootAction::Jump => {
            // Unleash the leash right before handing over: from this moment a hung app
            // can no longer wedge the board — it resets into DFU mode.
            let mut wdg = embassy_stm32::wdg::IndependentWatchdog::new(p.IWDG, IWDG_TIMEOUT_US);
            wdg.unleash();
            jump_to_app();
        }
        BootAction::Dfu => {}
    }

    defmt::info!("no valid app — entering DFU mode");

    let mut flash: Flash<'static, Blocking> = Flash::new_blocking(p.FLASH);

    let usb = embassy_stm32::usb::Driver::new(p.USB, Irqs, p.PA12, p.PA11);
    let cdc = CdcNcm::new(usb, uid::uid_mac());
    let (usb_device, ncm_runner, net_driver) = cdc.parts();

    spawner.spawn(usb_task(usb_device)).unwrap();
    spawner.spawn(ncm_task(ncm_runner)).unwrap();

    let (stack, net_runner) = net::stack(
        &NetConfig {
            ip: Ipv4Addr::new(11, 11, 11, 2),
            prefix_len: 24,
            gateway: None,
        },
        net_driver,
        uid::uid_seed(),
    );
    spawner.spawn(net_task(net_runner)).unwrap();

    static RX_BUF: StaticCell<[u8; MTU]> = StaticCell::new();
    static TX_BUF: StaticCell<[u8; MTU]> = StaticCell::new();
    let rx_buf = RX_BUF.init([0u8; MTU]);
    let tx_buf = TX_BUF.init([0u8; MTU]);
    let mut conn = FramedConn::new(stack, rx_buf, tx_buf);

    // Terminal accept loop: one connection at a time, re-arm after each session ends
    // (or fails). Committing an image resets us before we get here again.
    defmt::info!("dfu: update service listening on port {}", UPDATE_PORT);
    loop {
        match conn.accept(UPDATE_PORT).await {
            Ok(()) => {
                defmt::debug!("dfu: connection accepted");
                dfu_session(&mut conn, &mut flash).await;
            }
            Err(err) => defmt::debug!("dfu: no connection ({})", err),
        }
        conn.finish().await;
    }
}

type UsbDriver = embassy_stm32::usb::Driver<'static, embassy_stm32::peripherals::USB>;

#[embassy_executor::task]
async fn usb_task(mut device: mcu_net::cdc_ncm::UsbDevice<'static, UsbDriver>) -> ! {
    device.run().await
}

#[embassy_executor::task]
async fn ncm_task(class: mcu_net::cdc_ncm::NcmRunner<'static, UsbDriver, MTU>) -> ! {
    class.run().await
}

#[embassy_executor::task]
async fn net_task(mut runner: net::Runner<'static, mcu_net::cdc_ncm::NetDevice<'static, MTU>>) -> ! {
    runner.run().await
}
