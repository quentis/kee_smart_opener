//! # cc1101-embassy
//!
//! An async [Embassy](https://embassy.dev) driver for the CC1101 sub-1 GHz
//! RF transceiver, targeting [`embedded-hal`] 1.0 and [`embedded-hal-async`] 1.0.
//!
//! ## Features
//!
//! - Async-first design. In packet mode, GDO0 is awaited through [`Wait`].
//! - Two operating modes: packet mode, with hardware framing, and asynchronous
//!   serial mode, for raw bit streams such as OOK.
//! - Human-readable [`RadioConfig`] and [`PacketConfig`] builders, with no raw
//!   register values needed.
//! - Hardware CRC, variable or fixed packet length, RSSI/LQI status appending.
//! - Control of an external PA and LNA through the [`ExternalFrontEnd`] trait.
//! - Optional [`defmt`](https://defmt.rs) logging behind the `defmt` feature flag.
//! - `no_std`, no heap allocation.
//!
//! ## Operating modes
//!
//! [`Cc1101::new`] resets the chip and checks its identity. The driver is then
//! converted into one of the modes:
//!
//! - [`Cc1101PacketMode`], from [`Cc1101::into_packet_mode`], sends and receives
//!   whole packets through the FIFOs. It needs GDO0 and GDO2 pins.
//! - [`Cc1101AsyncSerialMode`], from [`Cc1101::into_async_serial_mode`], sets the
//!   chip's state, and the caller drives the bit stream on GDO0 with PIO, a UART
//!   or bit-banging.
//!
//! ## Cancellation and timeouts
//!
//! Packet-mode `transmit` and `receive` wait on GDO0 with no timeout. If the
//! call must return within a time limit, wrap it in a timeout, for example
//! `embassy_time::with_timeout`.
//!
//! Cancelling a call does not clean up. If a future from `transmit`, `receive`,
//! `start_tx` or `start_rx` is dropped before it completes, the PA or LNA may
//! stay on, and the chip may still be transmitting or receiving. Call `idle` on
//! the mode to return the chip to IDLE and turn the PA and LNA off. Dropping the
//! mode itself also turns the PA and LNA off, but does not stop the chip.
//!
//! ## Quick start
//!
//! ```rust,ignore
//! use cc1101_embassy::config::PacketConfig;
//! use cc1101_embassy::{Cc1101, Modulation, NoExternalFrontEnd, RadioConfig, TxPower};
//!
//! let radio_cfg = RadioConfig::new()
//!     .frequency_hz(433_920_000)
//!     .baud_rate(38_400)
//!     .modulation(Modulation::Gfsk)
//!     .tx_power(TxPower::Dbm0);
//! let packet_cfg = PacketConfig::new();
//!
//! let driver = Cc1101::new(spi, NoExternalFrontEnd).await?;
//! let mut radio = driver
//!     .into_packet_mode(&radio_cfg, &packet_cfg, gdo0, gdo2)
//!     .await?;
//!
//! radio.transmit(b"hello").await?;
//!
//! let mut buf = [0u8; 64];
//! let packet = radio.receive(&mut buf).await?;
//! ```
//!
//! ## Wiring (CC1101 SPI)
//!
//! | CC1101 pin | RP2040 (example) | Notes |
//! |-----------|-----------------|-------|
//! | VCC       | 3.3 V           | 1.8–3.6 V |
//! | GND       | GND             | |
//! | CSn       | GP5             | Active low chip select (managed by SpiDevice) |
//! | SCLK      | GP2             | SPI clock |
//! | MOSI (SI) | GP3             | SPI MOSI |
//! | MISO (SO) | GP4             | SPI MISO (also GDO1) |
//! | GDO0      | GP6             | Interrupt pin — packet RX/TX done |
//! | GDO2      | GP7             | Optional — sync word detect / RX threshold |
//!
//! [`embedded-hal`]: https://docs.rs/embedded-hal
//! [`embedded-hal-async`]: https://docs.rs/embedded-hal-async
//! [`Wait`]: embedded_hal_async::digital::Wait
//! [`RadioConfig`]: crate::config::RadioConfig
//! [`PacketConfig`]: crate::config::PacketConfig

#![no_std]
#![deny(missing_docs)]

pub mod config;
pub mod error;
pub(crate) mod regs;

mod driver;
mod front_end;

pub use config::{Modulation, PacketConfig, PacketLength, RadioConfig, SyncMode, TxPower};
pub use driver::Cc1101;
pub use front_end::{ExternalFrontEnd, NoExternalFrontEnd};
pub use driver::serial::Cc1101AsyncSerialMode;
pub use driver::packet::{Cc1101PacketMode, ReceivedPacket};
pub use error::{Error, FrontEndError};
pub use front_end::TxRxPinFrontEnd;
