use core::net::Ipv4Addr;

use embassy_net::{Config, Ipv4Cidr, Stack, StackResources, StaticConfigV4};
use heapless::Vec;
use static_cell::StaticCell;

/// Re-exported so a board can name the runner type in its `#[embassy_executor::task]` fns.
pub use embassy_net::Runner;

/// Static IPv4 configuration for the link. No DHCP: robot links are private point-to-point.
#[derive(Debug, Clone, Copy)]
pub struct NetConfig {
    pub ip: Ipv4Addr,
    pub prefix_len: u8,
    pub gateway: Option<Ipv4Addr>,
}

/// Shared socket registry: 8 sockets is enough for any single firmware binary today
/// (the update service uses one; the app's command interface uses one more).
static RESOURCES: StaticCell<StackResources<8>> = StaticCell::new();

/// Build an embassy-net stack on top of any network `driver`. The caller spawns
/// `runner.run()` as a terminal task (see the bootloader's `net_task`).
pub fn stack<'d, D>(cfg: &NetConfig, driver: D, seed: u64) -> (Stack<'static>, Runner<'static, D>)
where
    D: embassy_net::driver::Driver + 'static,
{
    let conf = Config::ipv4_static(StaticConfigV4 {
        address: Ipv4Cidr::new(cfg.ip.into(), cfg.prefix_len),
        gateway: cfg.gateway.map(Into::into),
        dns_servers: Vec::new(),
    });

    embassy_net::new(driver, conf, RESOURCES.init(StackResources::new()), seed)
}
