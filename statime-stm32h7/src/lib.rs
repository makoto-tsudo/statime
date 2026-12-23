//! Runs the [`statime`] PTP stack on the ethernet peripheral of the STM32H7, using
//! hardware timestamps and [embassy](https://embassy.dev).
//!
//! The program using this library sets up the chip and the network stack, and then
//! runs [`run`] in one of its tasks. See `examples/nucleo_h753zi.rs` for a complete
//! program.
//!
//! # Requirements
//!
//! - All embassy crates have to use the same git revision as this library.
//! - The program selects the chip with the features of `embassy-stm32`.
//! - The memory used by the ethernet DMA can not be in the DTCM. This applies to the
//!   `PacketQueue` and the buffer pool of the network stack.
//! - The buffers in that pool need a size and alignment that are multiples of 8 bytes.
//! - Every received packet uses two receive descriptors, so the `PacketQueue` needs
//!   more of them than without PTP.
#![no_std]

pub use statime;

mod clock;
mod port;
mod run;
mod status;

pub use clock::{ClockReader, PtpClock};
pub use run::{run, SetupError};
pub use status::Status;
