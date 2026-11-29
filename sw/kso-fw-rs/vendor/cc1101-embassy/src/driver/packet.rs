//! CC1101 packet mode driver implementation.

use embedded_hal_async::digital::Wait;
use embedded_hal_async::spi::SpiDevice;

use crate::config::{PacketConfig, PacketLength, RadioConfig};
use crate::error::Error;
use crate::{Cc1101, ExternalFrontEnd, regs};
use super::{rssi_raw_to_dbm};


// ---- Public types -----------------------------------------------------------

/// A received packet, returned by [`Cc1101PacketMode::receive`].
#[derive(Debug)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct ReceivedPacket {
    /// Number of payload bytes written into the caller's buffer.
    pub len: usize,
    /// Received signal strength in dBm.
    /// Only valid when `append_status` is enabled in [`PacketConfig`].
    pub rssi_dbm: i16,
    /// Link quality indicator (0–127; higher is better).
    /// Only valid when `append_status` is enabled in [`PacketConfig`].
    pub lqi: u8,
    /// Whether the hardware CRC was OK.
    /// Always `true` when `crc_enable` is set — packets failing CRC are dropped.
    pub crc_ok: bool,
}

/// Packet mode: the CC1101 sends and receives whole packets through its FIFOs,
/// with the sync word, length and CRC handled by the chip.
///
/// Built with [`Cc1101::into_packet_mode`]. `GDO0` must implement [`Wait`]: the
/// driver awaits it for the sync-word and end-of-packet events. `GDO2` is stored
/// but not awaited. `FE` is the board's [`ExternalFrontEnd`]. The driver enables
/// it around each transmission and reception, and turns it off when the mode is
/// dropped.
pub struct Cc1101PacketMode<SPI, FE: ExternalFrontEnd, GDO0, GDO2> {
    radio: Cc1101<SPI, FE>,
    gdo0:   GDO0,
    /// Stored for future use. GDO2 is set up as the RX FIFO threshold signal, but
    /// the driver polls RXBYTES instead of awaiting it.
    #[allow(dead_code)]
    gdo2:   GDO2,
    packet_config: PacketConfig,
}

/// Turn the external PA and LNA off when the mode is dropped.
///
/// This covers a mode dropped while it's still in TX or RX. The chip isn't
/// returned to IDLE here, because SPI is async and `drop` can't await.
impl<SPI, FE: ExternalFrontEnd, GDO0, GDO2> Drop for Cc1101PacketMode<SPI, FE, GDO0, GDO2> {
    fn drop(&mut self) {
        self.radio.front_end_off();
    }
}

impl<SPI, FE> Cc1101<SPI, FE>
where
    SPI: SpiDevice,
    FE: ExternalFrontEnd,
{
    /// Convert the driver into packet mode, configured from `radio_config` and
    /// `packet_config`.
    ///
    /// Takes the GDO0 and GDO2 pins. GDO0 is awaited by [`Cc1101PacketMode::transmit`]
    /// and [`Cc1101PacketMode::receive`]. The chip is configured before this returns,
    /// and it is left in IDLE. Fails if an SPI write fails.
    pub async fn into_packet_mode<GDO0: Wait, GDO2: Wait>(
        self,
        radio_config: &RadioConfig,
        packet_config: &PacketConfig,
        gdo0: GDO0,
        gdo2: GDO2,
    ) -> Result<Cc1101PacketMode<SPI, FE, GDO0, GDO2>, Error<SPI::Error>> {
        let mut cc1101 = Cc1101PacketMode {
            radio: self,
            gdo0: gdo0,
            gdo2: gdo2,
            packet_config: packet_config.clone(),
        };

        cc1101.configure(radio_config, packet_config).await?;

        Ok(cc1101)
    }
}


impl<SPI, FE, GDO0, GDO2> Cc1101PacketMode<SPI, FE, GDO0, GDO2>
where
    SPI:  SpiDevice,
    FE: ExternalFrontEnd,
    GDO0: Wait,
    GDO2: Wait,
{
    // ---- Configuration ------------------------------------------------------

    /// Configure the chip for packet mode: the shared RF registers from
    /// `radio_config`, then the packet engine from `packet_config`.
    ///
    /// Can be called again to reconfigure. [`Cc1101::into_packet_mode`] calls it
    /// once before returning the mode.
    pub async fn configure(
        &mut self,
        radio_config: &RadioConfig,
        packet_config: &PacketConfig,
    ) -> Result<(), Error<SPI::Error>> {
        self.configure_radio(radio_config).await?;
        self.configure_packet(packet_config).await
    }

    /// Write the shared RF registers.
    async fn configure_radio(&mut self, config: &RadioConfig) -> Result<(), Error<SPI::Error>> {
        self.radio.write_rf_registers(config).await
    }

    /// Write the packet-engine registers from a [`PacketConfig`]: sync word and
    /// mode, packet length, CRC, status appending, and the GDO0 and GDO2 signals.
    ///
    /// Stores the config for `transmit` and `receive` once the writes succeed.
    async fn configure_packet(&mut self, config: &PacketConfig) -> Result<(), Error<SPI::Error>> {
        // Strobe IDLE first — most registers can only be written in IDLE state
        self.radio.strobe(regs::SIDLE).await?;

        // Sync word
        self.radio.write_reg(regs::SYNC1, (config.sync_word >> 8) as u8).await?;
        self.radio.write_reg(regs::SYNC0, (config.sync_word & 0xFF) as u8).await?;

        // Packet format
        let (pktlen, pktctrl0) = Self::packet_registers(config);
        self.radio.write_reg(regs::PKTLEN, pktlen).await?;
        self.radio.write_reg(regs::PKTCTRL0, pktctrl0).await?;

        // PKTCTRL1: append status bytes, no address check
        let pktctrl1 = if config.append_status { 0x04 } else { 0x00 };
        self.radio.write_reg(regs::PKTCTRL1, pktctrl1).await?;

        // GDO0: assert when sync word received, de-assert at end of packet
        // This gives us a clean falling edge to wait on after TX/RX completes.
        self.radio.write_reg(regs::IOCFG0, regs::GDO_SYNC_WORD).await?;

        // GDO2: assert when RX FIFO at or above threshold
        self.radio.write_reg(regs::IOCFG2, regs::GDO_RX_FIFO_THRESHOLD).await?;

        // MDMCFG2: set SYNC_MODE only. The modulation bits were written by configure_radio.
        self.radio
            .update_reg(regs::MDMCFG2, regs::MDMCFG2_SYNC_MODE_MASK, config.sync_mode.mdmcfg2_bits())
            .await?;

        self.packet_config = config.clone();
        Ok(())
    }

    // ---- RSSI ---------------------------------------------------------------

    /// Read the current received signal strength in dBm.
    ///
    /// The chip must be in RX mode — call [`Cc1101PacketMode::start_rx`] first.
    /// This is useful as the very first hardware test: put the chip in RX,
    /// point a 433 MHz transmitter at it, and watch the value change.
    ///
    /// Returns dBm as a signed 16-bit value (typically –110 to –10 dBm).
    pub async fn read_rssi(&mut self) -> Result<i16, Error<SPI::Error>> {
        self.radio.read_rssi().await
    }

    /// Put the chip into TX mode. The PA is enabled first.
    ///
    /// If the future is dropped before it completes, the PA may stay on. Call
    /// [`Cc1101PacketMode::idle`] to recover.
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

    /// Put the chip into RX mode. The LNA is enabled first.
    ///
    /// If the future is dropped before it completes, the LNA may stay on. Call
    /// [`Cc1101PacketMode::idle`] to recover.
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

    /// Put the chip into IDLE mode, then turn the PA and LNA off.
    pub async fn idle(&mut self) -> Result<(), Error<SPI::Error>> {
        let result = self.radio.idle().await;
        self.radio.front_end_off();
        result
    }

    // ---- Transmit -----------------------------------------------------------

    /// Transmit one packet and wait until it has been sent.
    ///
    /// The payload length is checked first, so a rejected call leaves the PA off.
    /// Then the front end's `tx_on` is called, the payload is loaded into the TX
    /// FIFO, TX is strobed, and GDO0 is awaited through the sync-word and
    /// end-of-packet edges. The chip returns to IDLE and the front end is turned
    /// off on every path, including errors.
    ///
    /// Max payload: 61 bytes in variable-length mode, or the fixed length set in
    /// [`PacketConfig`].
    ///
    /// There is no timeout: if the packet never completes, the call does not
    /// return. Wrap the call in a timeout if it must return within a time limit.
    ///
    /// If the future is dropped before it completes, the PA and LNA stay on and
    /// the chip may still be transmitting. Call [`Cc1101PacketMode::idle`] to
    /// recover. See the crate documentation on cancellation.
    pub async fn transmit(&mut self, data: &[u8]) -> Result<(), Error<SPI::Error>> {
        let max_len = match self.packet_config.packet_length {
            PacketLength::Variable(n) => n as usize,
            PacketLength::Fixed(n) => n as usize,
        };

        // Check the payload before enabling the PA, so a rejected call leaves it off
        if data.len() > max_len {
            return Err(Error::PayloadTooLong);
        }

        if let Err(fault) = self.radio.front_end_tx_on().await {
            self.radio.front_end_off();
            return Err(Error::FrontEnd(fault));
        }
        let sent = self.send_packet(data).await;
        // The chip returns to IDLE by itself after TX; this also covers the error paths
        let idle = self.radio.idle().await;
        self.radio.front_end_off();

        sent?;
        idle
    }

    /// Load the TX FIFO, strobe TX, and wait until the packet has been sent.
    async fn send_packet(&mut self, data: &[u8]) -> Result<(), Error<SPI::Error>> {
        // Ensure we're in IDLE before touching the FIFO
        self.radio.strobe(regs::SIDLE).await?;
        self.radio.strobe(regs::SFTX).await?;

        // Write length byte (variable mode) then payload
        if matches!(self.packet_config.packet_length, PacketLength::Variable(_)) {
            self.radio.write_reg(regs::TXFIFO, data.len() as u8).await?;
        }
        self.radio.write_burst(regs::TXFIFO, data).await?;

        // Strobe TX — chip will calibrate then transmit
        self.radio.strobe(regs::STX).await?;

        // GDO0 is configured as SYNC_WORD: goes high when sync sent,
        // goes low when packet complete. Wait for the falling edge.
        self.gdo0.wait_for_high().await.map_err(|_| Error::UnexpectedState { state: 0 })?;
        self.gdo0.wait_for_low().await.map_err(|_| Error::UnexpectedState { state: 0 })?;

        Ok(())
    }

    // ---- Receive ------------------------------------------------------------

    /// Wait for one packet and return it.
    ///
    /// The front end's `rx_on` is called, the chip is put into RX, and GDO0 is
    /// awaited through the sync-word and end-of-packet edges. The payload is then
    /// copied into `buf`, and truncated if `buf` is shorter than the payload. The
    /// chip returns to IDLE and the front end is turned off on every path,
    /// including errors.
    ///
    /// Errors:
    /// - [`Error::RxFifoOverflow`]: the RX FIFO overflowed. It is flushed.
    /// - [`Error::CrcError`]: the CRC check failed, and `crc_enable` is set.
    ///
    /// There is no timeout: the call waits until a packet arrives. Wrap the call in
    /// a timeout if it must return within a time limit.
    ///
    /// If the future is dropped before it completes, the LNA stays on and the chip
    /// may still be receiving. Call [`Cc1101PacketMode::idle`] to recover. See the
    /// crate documentation on cancellation.
    pub async fn receive(&mut self, buf: &mut [u8]) -> Result<ReceivedPacket, Error<SPI::Error>> {
        if let Err(fault) = self.radio.front_end_rx_on().await {
            self.radio.front_end_off();
            return Err(Error::FrontEnd(fault));
        }
        let received = self.receive_packet(buf).await;
        // Back to IDLE on every path, then turn the LNA off
        let idle = self.radio.idle().await;
        self.radio.front_end_off();

        let packet = received?;
        idle?;
        Ok(packet)
    }

    /// Strobe RX, wait for one packet, and read it out of the RX FIFO.
    async fn receive_packet(&mut self, buf: &mut [u8]) -> Result<ReceivedPacket, Error<SPI::Error>> {
        self.radio.strobe(regs::SRX).await?;

        // Wait for a complete packet: GDO0 high (sync received), then low (end of packet)
        self.gdo0.wait_for_high().await.map_err(|_| Error::UnexpectedState { state: 0 })?;
        self.gdo0.wait_for_low().await.map_err(|_| Error::UnexpectedState { state: 0 })?;

        // Check for FIFO overflow
        let rxbytes = self.radio.read_status(regs::STATUS_RXBYTES).await?;
        if rxbytes & regs::RXFIFO_OVERFLOW != 0 {
            self.radio.strobe(regs::SFRX).await?;
            self.radio.strobe(regs::SIDLE).await?;
            return Err(Error::RxFifoOverflow);
        }

        let available = (rxbytes & 0x7F) as usize;
        if available == 0 {
            return Err(Error::UnexpectedState { state: 0 });
        }

        // Read length byte in variable mode
        // Variable length: the first FIFO byte is the length. Fixed length: it is in the config.
        let payload_len = match self.packet_config.packet_length {
            PacketLength::Variable(_) => self.radio.read_reg(regs::RXFIFO).await? as usize,
            PacketLength::Fixed(n) => n as usize,
        };

        let read_len = payload_len.min(buf.len());
        self.radio.read_burst(regs::RXFIFO, &mut buf[..read_len]).await?;

        // Read appended status bytes if configured (RSSI + LQI/CRC)
        let append_status = self.packet_config.append_status;
        let crc_enable    = self.packet_config.crc_enable;

        let (rssi_dbm, lqi, crc_ok) = if append_status {
            let rssi_raw = self.radio.read_reg(regs::RXFIFO).await?;
            let status   = self.radio.read_reg(regs::RXFIFO).await?;
            let crc_ok   = (status & 0x80) != 0;
            let lqi      = status & 0x7F;
            (rssi_raw_to_dbm(rssi_raw), lqi, crc_ok)
        } else {
            (0i16, 0u8, true)
        };

        if crc_enable && !crc_ok {
            return Err(Error::CrcError);
        }

        Ok(ReceivedPacket { len: read_len, rssi_dbm, lqi, crc_ok })
    }

    // ---- Packet register helpers --------------------------------------------

    /// Return the PKTLEN and PKTCTRL0 values for `config`.
    ///
    /// PKT_FORMAT is left at normal (00) and WHITE_DATA stays off.
    fn packet_registers(config: &PacketConfig) -> (u8, u8) {
        let (pktlen, len_config) = match config.packet_length {
            PacketLength::Fixed(n) => (n, regs::PKTCTRL0_LENGTH_CONFIG_FIXED),
            PacketLength::Variable(n) => (n, regs::PKTCTRL0_LENGTH_CONFIG_VARIABLE),
        };

        let crc_bit = if config.crc_enable { regs::PKTCTRL0_CRC_EN } else { 0 };
        (pktlen, crc_bit | len_config)
    }
}