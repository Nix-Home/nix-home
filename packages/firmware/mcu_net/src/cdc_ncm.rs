use static_cell::StaticCell;

use embassy_usb::class::cdc_ncm::{CdcNcmClass, State as UsbState};
use embassy_usb::class::cdc_ncm::embassy_net::State as NcmNetState;
use embassy_usb::Builder;
// Re-exported so a board can name these types in its `#[embassy_executor::task]` fns
// without taking a direct embassy dependency.
pub use embassy_usb::class::cdc_ncm::embassy_net::{Device as NetDevice, Runner as NcmRunner};
pub use embassy_usb::UsbDevice;

use crate::MTU;

/// CDC-NCM (Ethernet-over-USB) adapter — the only medium-specific part of `mcu_net`.
///
/// Owns all USB/NCM static state and builds everything; the binary spawns the three
/// tasks returned by [`parts`]. A future PHY-Ethernet board plugs its embassy-net
/// driver straight into [`crate::net::stack`] without touching anything else.
pub struct CdcNcm<D>
where
    D: embassy_usb::driver::Driver<'static>,
{
    usb_device: UsbDevice<'static, D>,
    ncm_runner: NcmRunner<'static, D, MTU>,
    net_device: NetDevice<'static, MTU>,
}

impl<D> CdcNcm<D>
where
    D: embassy_usb::driver::Driver<'static>,
{
    /// Build the CDC-NCM device. `mac` is this board's Ethernet address (use
    /// [`crate::uid::uid_mac`] on STM32 so the L2 identity survives reboots).
    pub fn new(usb: D, mac: [u8; 6]) -> Self {
        static CONFIG_DESC: StaticCell<[u8; 256]> = StaticCell::new();
        static BOS_DESC: StaticCell<[u8; 256]> = StaticCell::new();
        static CONTROL_BUF: StaticCell<[u8; 128]> = StaticCell::new();
        static USB_STATE: StaticCell<UsbState> = StaticCell::new();
        static NCM_NET_STATE: StaticCell<NcmNetState<MTU, 4, 4>> = StaticCell::new();

        let mut config = embassy_usb::Config::new(0xc0de, 0xcafe);
        config.manufacturer = Some("mcu_net");
        config.product = Some("MCU Board");
        config.max_power = 100;
        config.max_packet_size_0 = 64;

        let mut builder = Builder::new(
            usb,
            config,
            &mut CONFIG_DESC.init([0u8; 256])[..],
            &mut BOS_DESC.init([0u8; 256])[..],
            &mut [], // no MSOS descriptor
            &mut CONTROL_BUF.init([0u8; 128])[..],
        );

        // The NCM network-type descriptor wants the *peer's* MAC. On this point-to-point
        // link we use our own + 1 (billy5 convention); real addresses are learned via ARP.
        let mut peer_mac = mac;
        peer_mac[5] = peer_mac[5].wrapping_add(1);

        let class = CdcNcmClass::new(&mut builder, USB_STATE.init(UsbState::new()), peer_mac, 64);
        let usb_device = builder.build();

        let state = NCM_NET_STATE.init_with(|| NcmNetState::new());
        let (ncm_runner, net_device) = class.into_embassy_net_device::<MTU, 4, 4>(state, mac);

        Self {
            usb_device,
            ncm_runner,
            net_device,
        }
    }

    /// The three pieces a board has to run: the USB device runtime, the NCM data pump,
    /// and the embassy-net driver (feed it to [`crate::net::stack`]).
    pub fn parts(
        self,
    ) -> (UsbDevice<'static, D>, NcmRunner<'static, D, MTU>, NetDevice<'static, MTU>) {
        (self.usb_device, self.ncm_runner, self.net_device)
    }
}
