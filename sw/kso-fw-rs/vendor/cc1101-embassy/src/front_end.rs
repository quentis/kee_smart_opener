//! The external front end: the [`ExternalFrontEnd`] trait that the CC1101 driver
//! uses to switch an external PA and LNA, a no-op implementation, and a generic
//! implementation driven by two GPIO enable pins.

use core::convert::Infallible;

use embedded_hal::digital::{ErrorType, OutputPin};
use embedded_hal_async::delay::DelayNs;

use crate::error::FrontEndError;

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

/// An [`ExternalFrontEnd`] driven by a transmit-enable and a receive-enable GPIO.
///
/// `tx_en` enables the PA and `rx_en` enables the LNA. `tx_on` and `rx_on` drive
/// the other enable low before raising their own, then wait `settle_us`
/// microseconds before returning, so the path is ready when the chip starts.
///
/// The pins must have an infallible error type, as embassy-rp GPIO outputs do.
/// A pin write cannot fail, so the enable methods always return `Ok`. Any
/// front end that can fail, such as one behind an I2C expander, needs its own
/// [`ExternalFrontEnd`] implementation.
///
/// `D` is any async delay, for example `embassy_time::Delay`.
pub struct TxRxPinFrontEnd<TxEn, RxEn, D> {
    tx_en: TxEn,
    rx_en: RxEn,
    delay: D,
    settle_us: u32,
}

impl<TxEn, RxEn, D> TxRxPinFrontEnd<TxEn, RxEn, D>
where
    TxEn: OutputPin + ErrorType<Error = Infallible>,
    RxEn: OutputPin + ErrorType<Error = Infallible>,
    D: DelayNs,
{
    /// Create the front end and drive both enables low, so both paths start disabled.
    ///
    /// `settle_us` is the time to wait after each switch, in microseconds. Set it
    /// from measurements of the module's enable-to-ready time, with some margin.
    pub fn new(tx_en: TxEn, rx_en: RxEn, delay: D, settle_us: u32) -> Self {
        let mut front_end = Self { tx_en, rx_en, delay, settle_us };
        front_end.all_off();
        front_end
    }
}

impl<TxEn, RxEn, D> ExternalFrontEnd for TxRxPinFrontEnd<TxEn, RxEn, D>
where
    TxEn: OutputPin + ErrorType<Error = Infallible>,
    RxEn: OutputPin + ErrorType<Error = Infallible>,
    D: DelayNs,
{
    /// Disable the LNA, enable the PA, and wait for the settle time.
    async fn tx_on(&mut self) -> Result<(), FrontEndError> {
        infallible(self.rx_en.set_low());
        infallible(self.tx_en.set_high());
        self.delay.delay_us(self.settle_us).await;
        Ok(())
    }

    /// Disable the PA, enable the LNA, and wait for the settle time.
    async fn rx_on(&mut self) -> Result<(), FrontEndError> {
        infallible(self.tx_en.set_low());
        infallible(self.rx_en.set_high());
        self.delay.delay_us(self.settle_us).await;
        Ok(())
    }

    /// Drive both enables low.
    fn all_off(&mut self) {
        infallible(self.tx_en.set_low());
        infallible(self.rx_en.set_low());
    }
}

/// Unwrap a pin write result whose error type is [`Infallible`].
fn infallible<T>(result: Result<T, Infallible>) -> T {
    match result {
        Ok(value) => value,
        Err(never) => match never {},
    }
}

// ---- Tests ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use core::convert::Infallible;
    use core::future::Future;
    use core::pin::pin;
    use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};

    use embedded_hal::digital::{ErrorType, OutputPin};
    use embedded_hal_async::delay::DelayNs;

    use super::{ExternalFrontEnd, TxRxPinFrontEnd};

    /// A pin that records its level.
    struct MockPin {
        high: bool,
    }

    impl ErrorType for MockPin {
        type Error = Infallible;
    }

    impl OutputPin for MockPin {
        fn set_low(&mut self) -> Result<(), Infallible> {
            self.high = false;
            Ok(())
        }

        fn set_high(&mut self) -> Result<(), Infallible> {
            self.high = true;
            Ok(())
        }
    }

    /// A delay that records the total time requested and returns at once.
    struct MockDelay {
        total_us: u32,
    }

    impl DelayNs for MockDelay {
        async fn delay_ns(&mut self, _ns: u32) {}

        async fn delay_us(&mut self, us: u32) {
            self.total_us += us;
        }
    }

    /// Poll a future that completes without waiting on anything.
    fn block_on<F: Future>(future: F) -> F::Output {
        fn raw_waker() -> RawWaker {
            fn clone(_: *const ()) -> RawWaker {
                raw_waker()
            }
            fn no_op(_: *const ()) {}
            static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, no_op, no_op, no_op);
            RawWaker::new(core::ptr::null(), &VTABLE)
        }

        // SAFETY: the vtable's functions do nothing, so the waker is never misused.
        let waker = unsafe { Waker::from_raw(raw_waker()) };
        let mut cx = Context::from_waker(&waker);
        let mut future = pin!(future);
        loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
                return value;
            }
        }
    }

    fn front_end(settle_us: u32) -> TxRxPinFrontEnd<MockPin, MockPin, MockDelay> {
        TxRxPinFrontEnd::new(
            MockPin { high: true },
            MockPin { high: true },
            MockDelay { total_us: 0 },
            settle_us,
        )
    }

    #[test]
    fn new_starts_with_both_paths_disabled() {
        let fe = front_end(50);
        assert!(!fe.tx_en.high);
        assert!(!fe.rx_en.high);
    }

    #[test]
    fn tx_on_enables_pa_and_waits_for_settle() {
        let mut fe = front_end(50);
        assert_eq!(block_on(fe.tx_on()), Ok(()));
        assert!(fe.tx_en.high);
        assert!(!fe.rx_en.high);
        assert_eq!(fe.delay.total_us, 50);
    }

    #[test]
    fn rx_on_enables_lna_and_waits_for_settle() {
        let mut fe = front_end(120);
        assert_eq!(block_on(fe.rx_on()), Ok(()));
        assert!(!fe.tx_en.high);
        assert!(fe.rx_en.high);
        assert_eq!(fe.delay.total_us, 120);
    }

    #[test]
    fn switching_paths_leaves_only_the_new_path_enabled() {
        let mut fe = front_end(10);
        block_on(fe.tx_on()).unwrap();
        block_on(fe.rx_on()).unwrap();
        assert!(!fe.tx_en.high);
        assert!(fe.rx_en.high);
        block_on(fe.tx_on()).unwrap();
        assert!(fe.tx_en.high);
        assert!(!fe.rx_en.high);
    }

    #[test]
    fn all_off_disables_both_paths() {
        let mut fe = front_end(10);
        block_on(fe.tx_on()).unwrap();
        fe.all_off();
        fe.all_off();
        assert!(!fe.tx_en.high);
        assert!(!fe.rx_en.high);
    }
}
