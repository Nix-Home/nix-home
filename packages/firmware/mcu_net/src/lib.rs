#![no_std]
//! Medium-agnostic network services for MCUs.
//!
//! The crate sits *above* the physical network medium: everything is written against
//! embassy-net's `Driver` trait, and a medium adapter (today CDC-NCM over USB, tomorrow
//! a PHY-Ethernet driver) only has to produce one. That keeps this crate free of ARM,
//! USB, and PHY assumptions — it works for any MCU with some network interface.

pub mod bump;
pub mod net;
#[cfg(feature = "cdc-ncm")]
pub mod cdc_ncm;
pub mod tcp;
#[cfg(feature = "stm32-uid")]
pub mod uid;

/// Ethernet MTU — socket buffers in binaries must be `[u8; MTU]`.
pub const MTU: usize = 1514;
