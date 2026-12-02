//! A GPS receiver that sends NMEA over a UARTE and has a power-enable pin,
//! such as the Quectel L76K on the SenseCAP Solar Node P1-Pro.
//!
//! The receiver is only powered while it takes a fix: at boot, and then once
//! a day. The repeater sets its clock from each fix. The UARTE only runs while
//! the receiver is powered, so that its idle-high TX line cannot power the
//! receiver through its RX pin, and so that the UARTE's clock stops between
//! fixes.
use defmt::{info, warn};
use embassy_nrf::{
    Peri,
    buffered_uarte::{self, BufferedUarte},
    gpio::{AnyPin, Output, Pin},
    interrupt::typelevel::Binding,
    ppi::{AnyConfigurableChannel, AnyGroup, ConfigurableChannel, Group},
    timer,
    uarte::{self, Baudrate},
};
use embassy_time::{Duration, Instant, Timer, with_deadline};
use mcrs_nmea::NmeaParser;
use mcrs_repeater::{
    app::AppContext,
    platform::{Platform, Storage},
};

/// About a second of NMEA at 9600 baud. BufferedUarte needs an even length.
const RX_BUFFER_LEN: usize = 1024;
/// Nothing is sent to the receiver, but the UARTE needs a TX buffer.
const TX_BUFFER_LEN: usize = 16;
/// A receiver that has sent no valid NMEA by then is missing or faulty.
const DATA_TIMEOUT: Duration = Duration::from_secs(30);
/// A cold start under open sky takes under a minute; allow for a poor view.
const FIX_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// The position keeps improving for a while after the first fix.
const SETTLE_TIME: Duration = Duration::from_secs(60);
/// A fix a day keeps the clock within a few seconds.
const FIX_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const RETRY_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// A GPS receiver, and the peripherals that talk to it.
pub struct NrfGps<'d, U: uarte::Instance, T: timer::Instance, I> {
    uarte: Peri<'d, U>,
    timer: Peri<'d, T>,
    ppi_ch1: Peri<'d, AnyConfigurableChannel>,
    ppi_ch2: Peri<'d, AnyConfigurableChannel>,
    ppi_group: Peri<'d, AnyGroup>,
    rxd: Peri<'d, AnyPin>,
    txd: Peri<'d, AnyPin>,
    irq: I,
    power: Output<'d>,
    wake: Option<Output<'d>>,
    rx_buffer: [u8; RX_BUFFER_LEN],
    tx_buffer: [u8; TX_BUFFER_LEN],
}

impl<'d, U, T, I> NrfGps<'d, U, T, I>
where
    U: uarte::Instance,
    T: timer::Instance,
    I: Binding<<U as uarte::Instance>::Interrupt, buffered_uarte::InterruptHandler<U>> + Copy + 'd,
{
    /// `rxd` takes the receiver's TX line, and `txd` drives its RX line.
    /// `power` powers the receiver when high, and `wake`, for a receiver with
    /// a standby pin, keeps it running when high. Both should start low.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        uarte: Peri<'d, U>,
        timer: Peri<'d, T>,
        ppi_ch1: Peri<'d, impl ConfigurableChannel>,
        ppi_ch2: Peri<'d, impl ConfigurableChannel>,
        ppi_group: Peri<'d, impl Group>,
        rxd: Peri<'d, impl Pin>,
        txd: Peri<'d, impl Pin>,
        irq: I,
        power: Output<'d>,
        wake: Option<Output<'d>>,
    ) -> Self {
        Self {
            uarte,
            timer,
            ppi_ch1: ppi_ch1.into(),
            ppi_ch2: ppi_ch2.into(),
            ppi_group: ppi_group.into(),
            rxd: rxd.into(),
            txd: txd.into(),
            irq,
            power,
            wake,
            rx_buffer: [0; RX_BUFFER_LEN],
            tx_buffer: [0; TX_BUFFER_LEN],
        }
    }

    /// Takes a fix now and then once a day, and reports each to `context`.
    pub async fn run<P: Platform, S: Storage>(&mut self, context: &AppContext<P, S>) -> ! {
        loop {
            let interval = if self.acquire(context).await {
                FIX_INTERVAL
            } else {
                RETRY_INTERVAL
            };
            Timer::after(interval).await;
        }
    }

    /// Switches the receiver off. A board must do this before it sleeps, in
    /// case it stopped [`Self::run`] during a fix.
    pub fn power_off(&mut self) {
        if let Some(wake) = &mut self.wake {
            wake.set_low();
        }
        self.power.set_low();
    }

    fn power_on(&mut self) {
        self.power.set_high();
        if let Some(wake) = &mut self.wake {
            wake.set_high();
        }
    }

    /// Powers the receiver until its fix has settled, or until it gives up,
    /// and returns whether it had a fix.
    async fn acquire<P: Platform, S: Storage>(&mut self, context: &AppContext<P, S>) -> bool {
        self.power_on();
        context.update_gps_status(|status| {
            status.powered = true;
            status.receiving = false;
        });
        let mut config = uarte::Config::default();
        config.baudrate = Baudrate::Baud9600;
        let mut uart = BufferedUarte::new(
            self.uarte.reborrow(),
            self.timer.reborrow(),
            self.ppi_ch1.reborrow(),
            self.ppi_ch2.reborrow(),
            self.ppi_group.reborrow(),
            self.rxd.reborrow(),
            self.txd.reborrow(),
            self.irq,
            config,
            &mut self.rx_buffer,
            &mut self.tx_buffer,
        );

        let mut parser = NmeaParser::new();
        let started = Instant::now();
        let mut deadline = started + DATA_TIMEOUT;
        let mut receiving = false;
        let mut fixed = false;
        let mut bytes = [0; 64];
        loop {
            match with_deadline(deadline, uart.read(&mut bytes)).await {
                Ok(Ok(len)) => {
                    for &byte in &bytes[..len] {
                        if let Some(fix) = parser.push(byte) {
                            context.report_gps_fix(fix);
                            if !fixed {
                                fixed = true;
                                deadline = Instant::now() + SETTLE_TIME;
                                info!(
                                    "GPS: fix after {}s",
                                    started.elapsed().as_secs()
                                );
                            }
                        }
                    }
                    if !receiving && parser.sentences() > 0 {
                        receiving = true;
                        context.update_gps_status(|status| status.receiving = true);
                        if !fixed {
                            deadline = started + FIX_TIMEOUT;
                        }
                    }
                }
                // BufferedUarte reports no errors at present; pause rather
                // than spin if it starts to.
                Ok(Err(_)) => Timer::after_millis(100).await,
                Err(_) => break,
            }
        }
        drop(uart);
        self.power_off();
        context.update_gps_status(|status| status.powered = false);

        if !receiving {
            warn!("GPS: no data from the receiver");
        } else if !fixed {
            warn!("GPS: no fix");
        }
        fixed
    }
}
