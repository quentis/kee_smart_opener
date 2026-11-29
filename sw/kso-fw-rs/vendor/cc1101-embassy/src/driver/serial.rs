//! CC1101 async serial mode driver implementation.

use embedded_hal_async::spi::SpiDevice;

use crate::{Cc1101, Error, ExternalFrontEnd, RadioConfig, regs};

/// Asynchronous serial mode: the CC1101 transmits and receives a raw bit stream,
/// with no framing, sync word or CRC.
///
/// The caller drives the transmit data on GDO0 and reads the receive data on
/// GDO2, using PIO, a UART or bit-banging. The bit timing comes from the
/// configured baud rate. This mode only sets the chip's state.
///
/// Limitation: receive data is fixed to GDO2. Using GDO0 for both transmit and
/// receive is not supported.
///
/// Built with [`Cc1101::into_async_serial_mode`]. `FE` is the board's
/// [`ExternalFrontEnd`]. `start_tx` and `start_rx` enable it, `idle` turns it
/// off, and it is also turned off when the mode is dropped.
pub struct Cc1101AsyncSerialMode<SPI, FE: ExternalFrontEnd> {
    radio: Cc1101<SPI, FE>,
}

/// Turn the external PA and LNA off when the mode is dropped.
///
/// This covers a mode dropped while it's still in TX or RX. The chip isn't
/// returned to IDLE here, because SPI is async and `drop` can't await.
impl<SPI, FE: ExternalFrontEnd> Drop for Cc1101AsyncSerialMode<SPI, FE> {
    fn drop(&mut self) {
        self.radio.front_end_off();
    }
}

impl<SPI, FE> Cc1101<SPI, FE>
where
    SPI: SpiDevice,
    FE: ExternalFrontEnd,
{
    /// Convert the driver into asynchronous serial mode, configured from `config`.
    ///
    /// The chip is left in IDLE. Fails if an SPI write fails.
    pub async fn into_async_serial_mode(self, config: &RadioConfig) -> Result<Cc1101AsyncSerialMode<SPI, FE>, Error<SPI::Error>> {
        let mut cc1101 = Cc1101AsyncSerialMode { radio: self };

        cc1101.configure(config).await?;

        Ok(cc1101)
    }
}

impl<SPI, FE> Cc1101AsyncSerialMode<SPI, FE>
where
    SPI: SpiDevice,
    FE: ExternalFrontEnd,
{
    /// Write the shared RF registers, select the asynchronous serial format in
    /// PKTCTRL0, and set the GDO pins: GDO0 three-state (TX data in), GDO2 serial
    /// data output (RX data out). Can be called again to reconfigure.
    pub async fn configure(&mut self, config: &RadioConfig) -> Result<(), Error<SPI::Error>> {
        self.radio.write_rf_registers(config).await?;

        // This write disables data whitening, crc and sets fixed packet length, which has
        // no effect, because these are all disabled in Asynchronous Serial operation.
        let pktctrl0 = regs::PKTCTRL0_PKT_FORMAT_ASYNC_SERIAL << regs::PKTCTRL0_PKT_FORMAT_SHIFT;
        self.radio.write_reg(regs::PKTCTRL0, pktctrl0).await?;

        // GDO0: TX data input. Three-state, so the chip does not drive it.
        self.radio.write_reg(regs::IOCFG0, regs::GDO_HI_Z).await?;
        // GDO2: RX data output.
        self.radio.write_reg(regs::IOCFG2, regs::GDO_SERIAL_DATA).await?;
        Ok(())
    }

    // ---- RSSI ---------------------------------------------------------------

    /// Read the current received signal strength in dBm.
    ///
    /// The chip must be in RX mode — call [`Cc1101AsyncSerialMode::start_rx`] first.
    /// This is useful as the very first hardware test: put the chip in RX,
    /// point a 433 MHz transmitter at it, and watch the value change.
    ///
    /// Returns dBm as a signed 16-bit value (typically –110 to –10 dBm).
    pub async fn read_rssi(&mut self) -> Result<i16, Error<SPI::Error>> {
        self.radio.read_rssi().await
    }

    /// Enable the PA and put the chip into TX mode. The caller then drives GDO0.
    ///
    /// Asynchronous serial has no end-of-packet event, so TX continues until
    /// [`Cc1101AsyncSerialMode::idle`] is called.
    ///
    /// If the future is dropped before it completes, the PA may stay on. Call
    /// [`Cc1101AsyncSerialMode::idle`] to recover.
    pub async fn start_tx(&mut self) -> Result<(), Error<SPI::Error>> {
        let result = match self.radio.front_end_tx_on().await {
            Ok(()) => self.radio.start_tx().await,
            Err(fault) => Err(Error::FrontEnd(fault)),
        };
        if result.is_err() {
            self.radio.front_end_off();
        }
        result
    }

    /// Enable the LNA and put the chip into RX mode. The caller then reads GDO2.
    ///
    /// The chip stays in RX until [`Cc1101AsyncSerialMode::idle`] is called.
    ///
    /// If the future is dropped before it completes, the LNA may stay on. Call
    /// [`Cc1101AsyncSerialMode::idle`] to recover.
    pub async fn start_rx(&mut self) -> Result<(), Error<SPI::Error>> {
        let result = match self.radio.front_end_rx_on().await {
            Ok(()) => self.radio.start_rx().await,
            Err(fault) => Err(Error::FrontEnd(fault)),
        };
        if result.is_err() {
            self.radio.front_end_off();
        }
        result
    }

    /// Put the chip into IDLE mode, then turn the PA and LNA off. This ends both
    /// TX and RX in this mode.
    pub async fn idle(&mut self) -> Result<(), Error<SPI::Error>> {
        let result = self.radio.idle().await;
        self.radio.front_end_off();
        result
    }
}
