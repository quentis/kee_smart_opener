//! The shared CC1101 core: chip reset and identity check, SPI access, and the RF
//! register setup common to every operating mode. The packet and asynchronous
//! serial modes are built on top of it, in the `packet` and `serial` submodules.

pub mod packet;
pub mod serial;

use embedded_hal_async::spi::{Operation, SpiDevice};

use crate::config::{self, Modulation, RadioConfig, SyncMode};
use crate::error::{Error, FrontEndError};
use crate::regs;

// ---- Driver struct ----------------------------------------------------------

/// Control of the external RF front end (power amplifier and LNA) between the
/// CC1101 and the antenna.
///
/// The CC1101 does not drive these signals itself. The driver calls these
/// methods at the matching state transitions, so the front end is enabled before
/// the chip transmits or receives, and disabled only after the chip is back in IDLE.
///
/// Implementations are board-specific. Boards without an external PA can use
/// [`NoExternalFrontEnd`].
///
/// # Call order
///
/// - Transmit: [`tx_on`](ExternalFrontEnd::tx_on), then the driver strobes TX, sends the
///   data, returns to IDLE, then calls [`all_off`](ExternalFrontEnd::all_off).
/// - Receive: [`rx_on`](ExternalFrontEnd::rx_on), then the driver strobes RX. The driver
///   calls [`all_off`](ExternalFrontEnd::all_off) after returning to IDLE.
///
/// # Contract
///
/// - `tx_on` and `rx_on` return `Ok` only when the path is ready to use. Include
///   any settle time the module needs, because the driver starts the radio as
///   soon as the future completes. If the path cannot be enabled, return
///   [`FrontEndError::Fault`]. The driver then turns the front end off and does
///   not start the chip.
/// - `tx_on` and `rx_on` leave the other path disabled. The implementation
///   handles the switch between paths itself.
/// - `all_off` must be safe to call in any state, more than once, and while
///   handling an error. It must leave the PA and LNA disabled. It returns no
///   error, because it runs from `Drop` and on error paths where a failure
///   cannot be acted on. It should try to disable both paths and must not panic.
#[allow(async_fn_in_trait)]
pub trait ExternalFrontEnd {
    /// Enable the transmit path of the front end.
    ///
    /// Returns `Ok` once the PA is ready for the chip to transmit, including any
    /// settle time the module requires. Returns [`FrontEndError`] if it cannot.
    async fn tx_on(&mut self) -> Result<(), FrontEndError>;

    /// Enable the receive path of the front end.
    ///
    /// Returns `Ok` once the LNA is ready for the chip to receive, including any
    /// settle time the module requires. Returns [`FrontEndError`] if it cannot.
    async fn rx_on(&mut self) -> Result<(), FrontEndError>;

    /// Disable the PA and LNA.
    ///
    /// Called after the chip has returned to IDLE, and when the mode holding the driver is dropped.
    /// Must be safe to call in any state and more than once.
    ///
    /// Synchronous, so that `Drop` can call it.
    fn all_off(&mut self);
}

/// An [`ExternalFrontEnd`] for boards without an external PA or LNA.
///
/// The enable methods return `Ok` without doing anything, and `all_off` does
/// nothing, so the driver behaves as if no front end is present. The calls
/// compile to nothing, so there's no runtime cost.
///
/// Use it for boards with no external PA, and in tests where the front end
/// isn't part of what's being checked. Don't use it on a board that has a PA:
/// the PA stays off, so transmission produces no output and no error.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoExternalFrontEnd;

impl ExternalFrontEnd for NoExternalFrontEnd {
    /// Returns `Ok` without doing anything.
    async fn tx_on(&mut self) -> Result<(), FrontEndError> {
        Ok(())
    }

    /// Returns `Ok` without doing anything.
    async fn rx_on(&mut self) -> Result<(), FrontEndError> {
        Ok(())
    }

    /// Does nothing.
    fn all_off(&mut self) {}
}

/// The shared CC1101 driver core.
///
/// `SPI` must implement [`SpiDevice`]; it manages chip select itself. `FE` is
/// the board's [`ExternalFrontEnd`], or [`NoExternalFrontEnd`] when the board has
/// no external PA or LNA.
///
/// The core holds only what every mode needs. Call [`Cc1101::new`] to reset the
/// chip and check its identity, then convert it into an operating mode with
/// [`Cc1101::into_packet_mode`] or [`Cc1101::into_async_serial_mode`]. Each mode
/// applies its own register setup.
pub struct Cc1101<SPI, FE> {
    spi: SPI,
    external_front_end: FE,
}

impl<SPI, FE> Cc1101<SPI, FE>
where
    SPI: SpiDevice,
    FE: ExternalFrontEnd,
{
    /// Create a new CC1101 driver, reset the chip, and verify its identity.
    ///
    /// # Errors
    /// Returns [`Error::InvalidChip`] if the part number or version register
    /// doesn't match a CC1101, indicating a wiring problem.
    pub async fn new(
        spi:  SPI,
        external_front_end: FE,
    ) -> Result<Self, Error<SPI::Error>> {
        let mut dev = Self { spi, external_front_end };

        dev.reset().await?;

        // Verify chip identity
        let part    = dev.read_status(regs::STATUS_PARTNUM).await?;
        let version = dev.read_status(regs::STATUS_VERSION).await?;

        // CC1101 always returns 0x00 for PARTNUM; VERSION is typically 0x04 or 0x14
        if part != 0x00 || (version != 0x04 && version != 0x14) {
            return Err(Error::InvalidChip { part, version });
        }

        Ok(dev)
    }

    // ---- Configuration ------------------------------------------------------

    /// Write the RF registers shared by every mode: frequency, data rate,
    /// deviation, channel, TX power, and the datasheet's recommended values.
    ///
    /// Also writes the modulation bits of `MDMCFG2` with sync detection off. A
    /// mode that needs sync detection sets its `SYNC_MODE` bits afterwards. The
    /// chip is left in IDLE.
    async fn write_rf_registers(&mut self, config: &RadioConfig) -> Result<(), Error<SPI::Error>> {
        // Strobe IDLE first — most registers can only be written in IDLE state
        self.strobe(regs::SIDLE).await?;

        // Frequency
        let (freq2, freq1, freq0) = config.freq_registers();
        self.write_reg(regs::FREQ2, freq2).await?;
        self.write_reg(regs::FREQ1, freq1).await?;
        self.write_reg(regs::FREQ0, freq0).await?;

        // Baud rate
        let (mdmcfg4, mdmcfg3) = config.baud_rate_registers();
        self.write_reg(regs::MDMCFG4, mdmcfg4).await?;
        self.write_reg(regs::MDMCFG3, mdmcfg3).await?;

        // Modulation and sync mode
        // Sync detection is off here. A mode that needs it sets SYNC_MODE afterwards.
        self.write_reg(regs::MDMCFG2, config::mdmcfg2(config.modulation, SyncMode::None)).await?;

        // Deviation (FSK/GFSK only — OOK ignores this)
        self.write_reg(regs::DEVIATN, config.deviation_register()).await?;

        // Channel
        self.write_reg(regs::CHANNR, config.channel).await?;

        // TX power. OOK keys the PA: logic 1 uses PATABLE[PA_POWER], logic 0 uses
        // PATABLE[0]. So for OOK, index 0 must be off (0x00) and index 1 the power.
        // Other modulations use a single entry at index 0.
        let power = config.tx_power.patable_byte();
        match config.modulation {
            Modulation::Ook => {
                self.write_reg(regs::FREND0, 0x11).await?; // PA_POWER = 1
                self.write_patable_ook(0x00, power).await?;
            }
            _ => {
                self.write_reg(regs::FREND0, 0x10).await?; // PA_POWER = 0
                self.write_patable(power).await?;
            }
        }

        // Recommended register values from datasheet (Table 41)
        // These improve sensitivity and should always be applied.
        self.write_reg(regs::AGCCTRL2, 0x43).await?;
        self.write_reg(regs::TEST2,    0x81).await?;
        self.write_reg(regs::TEST1,    0x35).await?;
        self.write_reg(regs::TEST0,    0x09).await?;
        self.write_reg(regs::FSCAL3,   0xE9).await?;
        self.write_reg(regs::FSCAL2,   0x2A).await?;
        self.write_reg(regs::FSCAL1,   0x00).await?;
        self.write_reg(regs::FSCAL0,   0x1F).await?;

        // Auto-calibrate when going from IDLE to RX/TX
        self.write_reg(regs::MCSM0, 0x18).await?;

        // After RX: stay in IDLE. After TX: go to IDLE.
        // This keeps state simple — the driver always commands the next action.
        self.write_reg(regs::MCSM1, 0x00).await?;

        Ok(())
    }

    // ---- RSSI ---------------------------------------------------------------

    /// Read the current received signal strength in dBm.
    ///
    /// The chip must be in RX mode.
    /// This is useful as the very first hardware test: put the chip in RX,
    /// point a 433 MHz transmitter at it, and watch the value change.
    ///
    /// Returns dBm as a signed 16-bit value (typically –110 to –10 dBm).
    pub async fn read_rssi(&mut self) -> Result<i16, Error<SPI::Error>> {
        let raw = self.read_status(regs::STATUS_RSSI).await?;
        Ok(rssi_raw_to_dbm(raw))
    }

    /// Strobe RX. Does not touch the front end. Only the operating modes call
    /// this, and they enable the front end themselves.
    async fn start_rx(&mut self) -> Result<(), Error<SPI::Error>> {
        self.strobe(regs::SRX).await
    }

    /// Strobe IDLE. Does not touch the front end. Only the operating modes call
    /// this, and they turn the front end off themselves.
    async fn idle(&mut self) -> Result<(), Error<SPI::Error>> {
        self.strobe(regs::SIDLE).await
    }

    /// Strobe TX. The chip calibrates first, then transmits from the FIFO or
    /// from GDO0, depending on the mode. Does not touch the front end. Only the
    /// operating modes call this, and they enable the front end themselves.
    async fn start_tx(&mut self) -> Result<(), Error<SPI::Error>> {
        self.strobe(regs::STX).await
    }

    // ---- SPI primitives (private) -------------------------------------------

    /// Reset the CC1101 to power-on defaults via the SRES strobe.
    async fn reset(&mut self) -> Result<(), Error<SPI::Error>> {
        // Each SPI transaction pulses CSn, which covers the datasheet's power-up
        // sequence before SRES.
        self.strobe(regs::SRES).await
    }

    /// Write a single configuration register.
    async fn write_reg(&mut self, addr: u8, value: u8) -> Result<(), Error<SPI::Error>> {
        // Header byte: write (bit 7 = 0), single (bit 6 = 0), address [5:0]
        self.spi
            .transaction(&mut [
                Operation::Write(&[addr & 0x3F, value]),
            ])
            .await
            .map_err(Error::Spi)
    }

    /// Read a configuration register.
    async fn read_reg(&mut self, addr: u8) -> Result<u8, Error<SPI::Error>> {
        let mut buf = [0u8; 1];
        self.spi
            .transaction(&mut [
                Operation::Write(&[addr | regs::READ]),
                Operation::Read(&mut buf),
            ])
            .await
            .map_err(Error::Spi)?;
        Ok(buf[0])
    }

    /// Update a configuration register.
    async fn update_reg(&mut self, addr: u8, mask: u8, value: u8) -> Result<(), Error<SPI::Error>> {
        let current = self.read_reg(addr).await?;
        self.write_reg(addr, (current & !mask) | (value & mask)).await
    }

    /// Read a status register (burst bit set, read bit set).
    async fn read_status(&mut self, addr: u8) -> Result<u8, Error<SPI::Error>> {
        let mut buf = [0u8; 1];
        self.spi
            .transaction(&mut [
                Operation::Write(&[addr | regs::READ | regs::BURST]),
                Operation::Read(&mut buf),
            ])
            .await
            .map_err(Error::Spi)?;
        Ok(buf[0])
    }

    /// Issue a strobe command (single-byte write, no data).
    async fn strobe(&mut self, cmd: u8) -> Result<(), Error<SPI::Error>> {
        self.spi
            .transaction(&mut [
                Operation::Write(&[cmd]),
            ])
            .await
            .map_err(Error::Spi)
    }

    /// Burst write to a register (multiple bytes in one CS assertion).
    async fn write_burst(&mut self, addr: u8, data: &[u8]) -> Result<(), Error<SPI::Error>> {
        // Header: write, burst, address
        let header = [addr | regs::BURST];
        self.spi
            .transaction(&mut [
                Operation::Write(&header),
                Operation::Write(data),
            ])
            .await
            .map_err(Error::Spi)
    }

    /// Burst read from a register.
    async fn read_burst(&mut self, addr: u8, buf: &mut [u8]) -> Result<(), Error<SPI::Error>> {
        let header = [addr | regs::READ | regs::BURST];
        self.spi
            .transaction(&mut [
                Operation::Write(&header),
                Operation::Read(buf),
            ])
            .await
            .map_err(Error::Spi)
    }

    /// Write the PA table (single entry — index 0 only for non-ASK use).
    async fn write_patable(&mut self, value: u8) -> Result<(), Error<SPI::Error>> {
        self.spi
            .transaction(&mut [
                Operation::Write(&[regs::PATABLE | regs::BURST, value]),
            ])
            .await
            .map_err(Error::Spi)
    }

    /// Write PA table entries 0 (logic 0 level) and 1 (logic 1 level) for OOK.
    async fn write_patable_ook(&mut self, off: u8, on: u8) -> Result<(), Error<SPI::Error>> {
        self.spi
            .transaction(&mut [
                Operation::Write(&[regs::PATABLE | regs::BURST, off, on]),
            ])
            .await
            .map_err(Error::Spi)
    }

}

// The front-end helpers need only the `ExternalFrontEnd` bound, so the `Drop` impls
// in the mode modules can call `front_end_off` without an `SpiDevice` bound.
impl<SPI, FE: ExternalFrontEnd> Cc1101<SPI, FE> {
    /// Enable the front end's transmit path.
    async fn front_end_tx_on(&mut self) -> Result<(), FrontEndError> {
        self.external_front_end.tx_on().await
    }

    /// Enable the front end's receive path.
    async fn front_end_rx_on(&mut self) -> Result<(), FrontEndError> {
        self.external_front_end.rx_on().await
    }

    /// Turn the front end's PA and LNA off.
    fn front_end_off(&mut self) {
        self.external_front_end.all_off();
    }
}

// ---- Free functions ---------------------------------------------------------

/// Convert raw CC1101 RSSI register byte to dBm.
///
/// Formula from datasheet section 17.3:
///   if RSSI_dec >= 128: RSSI_dBm = (RSSI_dec - 256) / 2 - RSSI_offset
///   else:               RSSI_dBm = RSSI_dec / 2 - RSSI_offset
/// RSSI_offset = 74 dB (typical for CC1101)
pub(crate) fn rssi_raw_to_dbm(raw: u8) -> i16 {
    const RSSI_OFFSET: i16 = 74;
    if raw >= 128 {
        ((raw as i16 - 256) / 2) - RSSI_OFFSET
    } else {
        (raw as i16 / 2) - RSSI_OFFSET
    }
}

// ---- Tests ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rssi_positive_raw() {
        // raw=0x72 (114 decimal): 114/2 - 74 = -17 dBm
        assert_eq!(rssi_raw_to_dbm(0x72), -17);
    }

    #[test]
    fn rssi_negative_raw() {
        // raw=0xEC (236 decimal): (236-256)/2 - 74 = -10 - 74 = -84 dBm
        assert_eq!(rssi_raw_to_dbm(0xEC), -84);
    }

    #[test]
    fn rssi_boundary_128() {
        // raw=0x80 (128): (128-256)/2 - 74 = -64 - 74 = -138 dBm (noise floor)
        assert_eq!(rssi_raw_to_dbm(0x80), -138);
    }

    #[test]
    fn rssi_zero() {
        // raw=0x00: 0/2 - 74 = -74 dBm
        assert_eq!(rssi_raw_to_dbm(0x00), -74);
    }
}
