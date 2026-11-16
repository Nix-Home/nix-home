#![no_std]
#![no_main]

//! Demo application for the STM32F303VCTx integration board — and the test oracle for
//! the OTA update protocol.
//!
//! Linked into the ACTIVE slot (0x0801_E000, see `memory.x`) — the same region uploads
//! write into. What it does:
//!
//! * serves the update protocol on port 5000 over USB CDC-NCM: `Hash` answers with the
//!   SHA-256 of its own image, `EnterUpdateMode` stages an update (BootState
//!   UPDATE_PENDING + reset into DFU mode), `Reboot` resets immediately;
//! * self-registers on first boot — if the BootState block is absent it records this
//!   image's hash and length (the bootloader only jumps here when state is verified or
//!   blank, so this never clobbers a pending update);
//! * pets the IWDG that the bootloader unleashed before jumping (~every 2 s against
//!   the ~16 s timeout). A hung app trips the watchdog; the bootloader then enters DFU
//!   mode and the host recovers it with `Reboot` (image still valid) or a re-upload.

use {defmt_rtt as _, panic_probe as _};

use core::net::Ipv4Addr;

use embassy_executor::Spawner;
use embassy_stm32::flash::{Blocking, Flash, MAX_ERASE_SIZE};
use embassy_stm32::{bind_interrupts, peripherals, time::mhz, usb, Config};
use firmware_update_messages::{
    BootState, BOOT_STATE_MAGIC, FLAG_ACTIVE_VALID, FLAG_UPDATE_PENDING, Reason, Request, Response,
    UPDATE_PORT,
};
use mcu_net::bump::BumpAlloc;
// embassy-net and defmt pull in `alloc` symbols — see mcu_net::bump for why this exists.
#[global_allocator]
static ALLOC: BumpAlloc = BumpAlloc;

use mcu_net::cdc_ncm::CdcNcm;
use mcu_net::net::{self, NetConfig};
use mcu_net::tcp::FramedConn;
use mcu_net::{uid, MTU};
use sha2::{Digest, Sha256};
use static_cell::StaticCell;

const FLASH_BASE: u32 = 0x0800_0000;
/// Origin of the ACTIVE slot — must match the FLASH region in `memory.x`.
const ACTIVE_ORIGIN: u32 = 0x0801_E000;
/// BootState page, relative to flash start (pages 56-59).
const STATE_OFF: u32 = 0x1C_000;

// End of this image's flash-resident bytes — provided by `memory.x` (the linker script
// computes it from the layout of `.data`, the last section with a load area in flash).
// `[ACTIVE_ORIGIN, __fw_image_end)` is exactly the span the host extracts from this ELF
// and hashes, so self-registration and `Hash` use the identical byte range.
extern "C" {
    static __fw_image_end: u32;
}

fn image_len() -> u32 {
    let end = unsafe { __fw_image_end };
    end - ACTIVE_ORIGIN
}

/// SHA-256 of our own image region — pure flash reads while executing, which is safe.
fn self_hash() -> [u8; 32] {
    let data =
        unsafe { core::slice::from_raw_parts(ACTIVE_ORIGIN as *const u8, image_len() as usize) };
    let mut hasher = Sha256::new();
    for chunk in data.chunks(1024) {
        hasher.update(chunk);
    }
    hasher.finalize().into()
}

fn load_state() -> BootState {
    BootState::read_from(FLASH_BASE + STATE_OFF)
}

/// First-boot self-registration: record this image in the BootState block when no
/// (valid) state exists. The bootloader only jumps here with a verified or blank state,
/// so writing can never clobber an update pending by another image.
fn self_register(flash: &mut Flash<'static, Blocking>) {
    if load_state().is_active_valid() {
        return;
    }

    let state = BootState {
        magic: BOOT_STATE_MAGIC,
        flags: FLAG_ACTIVE_VALID,
        image_len: image_len(),
        active_hash: self_hash(),
    };
    let mut bytes = [0xFFu8; 48];
    state.to_flash_bytes(&mut bytes);

    if flash
        .blocking_erase(STATE_OFF, STATE_OFF + MAX_ERASE_SIZE as u32)
        .and_then(|()| flash.blocking_write(STATE_OFF, &bytes))
        .is_err()
    {
        // Embassy's flash error only implements defmt 0.3's Format — log a fixed string.
        defmt::warn!("self-register: flash write failed");
        return;
    }
    defmt::info!("self-registered image: len={}", state.image_len);
}

// --- Update protocol (port 5000, served by the RUNNING app) ----------------------

/// One host connection against the running app. `Upload`/`Switch` are rejected — they
/// only mean anything in DFU mode. The update flow is: Hash → EnterUpdateMode (→ reset
/// into DFU) → bootloader takes over. Recovery flow: Hash (+ Reboot if still valid).
async fn app_session(conn: &mut FramedConn<'static>, flash: &mut Flash<'static, Blocking>) {
    loop {
        let req = match conn.recv_msg::<Request>().await {
            Ok(r) => r,
            Err(_err) => {
                defmt::debug!("update: session ended (network error)");
                return;
            }
        };

        match req {
            Request::Hash => {
                let resp = Response::Hash {
                    hash: self_hash(),
                    image_len: image_len(),
                    dfu_active: false, // we are the running app, not DFU mode
                };
                conn.send_msg(&resp).await.ok();
            }

            Request::EnterUpdateMode { expected_hash } => match stage_update(flash, expected_hash) {
                Ok(()) => {
                    defmt::info!("update: staged — resetting into DFU mode");
                    let _ = conn.send_msg(&Response::Ok).await;
                    hard_reset();
                }
                Err(()) => {
                    // Could not record UPDATE_PENDING — do NOT reset: the bootloader would
                    // just re-jump us and the host's upload would never land. Stay up,
                    // report the failure; the host can retry.
                    defmt::error!("update: staging failed (flash error) — staying in app");
                    let _ = conn.send_msg(&Response::Failure(Reason::FlashError)).await;
                }
            },

            Request::Reboot => {
                defmt::info!("update: reboot requested");
                let _ = conn.send_msg(&Response::Ok).await;
                hard_reset();
            }

            Request::Upload { .. } | Request::Switch { .. } => {
                let _ = conn.send_msg(&Response::Failure(Reason::Unsupported)).await;
            }
        }
    }
}

/// Stage an update: set UPDATE_PENDING in BootState (a different flash page than our
/// code, so this is safe in-place) and return for the caller to reset. The bootloader
/// will see the flag on next boot and enter DFU mode, where the host uploads + commits.
fn stage_update(
    flash: &mut Flash<'static, Blocking>,
    expected_hash: [u8; 32],
) -> Result<(), ()> {
    let state = BootState {
        magic: BOOT_STATE_MAGIC,
        flags: FLAG_UPDATE_PENDING, // UPDATE_PENDING only — ACTIVE_VALID dropped on purpose
        image_len: 0, // unused while pending; the bootloader's commit fills the real value
        active_hash: expected_hash,
    };
    let mut bytes = [0xFFu8; 48];
    state.to_flash_bytes(&mut bytes);

    flash
        .blocking_erase(STATE_OFF, STATE_OFF + MAX_ERASE_SIZE as u32)
        .and_then(|()| flash.blocking_write(STATE_OFF, &bytes))
        .map_err(|_e| ())
}

// --- IWDG -------------------------------------------------------------------------

/// IWDG->KR, reset key. The bootloader unleashed the watchdog before jumping to us and
/// it cannot be stopped again — a hung app resets the chip instead of wedging. Pet it
/// by writing the reset key directly (embassy's `IndependentWatchdog` wrapper would
/// rewrite the prescaler/reload registers of an already-running watchdog).
const IWDG_KR: *mut u32 = 0x4000_300C as *mut u32;

#[embassy_executor::task]
async fn wdg_task() -> ! {
    loop {
        // ~16 s timeout (±LSI drift); pet every 2 s.
        embassy_time::Timer::after(embassy_time::Duration::from_secs(2)).await;
        unsafe { core::ptr::write_volatile(IWDG_KR, 0xAAAA) };
    }
}

// --- main --------------------------------------------------------------------------

#[embassy_executor::main]
async fn main(spawner: Spawner) {
    defmt::info!("firmware starting");
    defmt::info!("image: len={} end={}", image_len(), unsafe { __fw_image_end });

    // Same clock tree as the bootloader (billy5 convention for this board):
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

    let p = embassy_stm32::init(config);

    let mut flash: Flash<'static, Blocking> = Flash::new_blocking(p.FLASH);
    self_register(&mut flash);

    let usb = embassy_stm32::usb::Driver::new(p.USB, Irqs, p.PA12, p.PA11);
    let cdc = CdcNcm::new(usb, uid::uid_mac());
    let (usb_device, ncm_runner, net_driver) = cdc.parts();

    spawner.spawn(usb_task(usb_device)).unwrap();
    spawner.spawn(ncm_task(ncm_runner)).unwrap();
    spawner.spawn(wdg_task()).unwrap();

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

    // Terminal accept loop: one connection at a time, re-arm after each session ends.
    defmt::info!("update service listening on port {}", UPDATE_PORT);
    loop {
        match conn.accept(UPDATE_PORT).await {
            Ok(()) => {
                defmt::debug!("update: connection accepted");
                app_session(&mut conn, &mut flash).await;
            }
            Err(err) => defmt::debug!("update: no connection ({})", err),
        }
        conn.finish().await;
    }
}

bind_interrupts!(
    struct Irqs {
        USB_LP_CAN_RX0 => usb::InterruptHandler<peripherals::USB>;
    }
);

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

/// Reset the chip (RCC->AIR = key 0x5FA + SYSRESETREQ).
fn hard_reset() -> ! {
    unsafe {
        core::ptr::write_volatile(0x4000_0300 as *mut u32, 0x05FA_50FA);
    }
    loop {
        core::hint::black_box(())
    }
}
