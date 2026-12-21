//! Clean-room 64-bit Windows `IASIO` COM driver for USB Audio Class 1.0 devices.

pub mod asio_abi;
pub mod com;
pub mod driver;

pub use com::{CLSID_UAC1_ASIO, CLSID_UAC1_ASIO_STR, DRIVER_DESCRIPTION};
