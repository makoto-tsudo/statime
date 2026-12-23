use embassy_net::driver;
use embassy_ptp_driver::Timestamp;
use embassy_stm32::{
    eth,
    gpio::{AfType, Flex, OutputType, Speed},
    pac,
    peripherals::{ETH, PB5},
    Peri,
};
use statime::{
    config::TimePropertiesDS,
    time::{Duration, Time},
};

const NANOS_PER_SEC: u64 = 1_000_000_000;

/// The clock in the ethernet peripheral, which also timestamps the packets
pub struct PtpClock {
    inner: eth::PtpClock<ETH>,
}

impl PtpClock {
    pub fn new(inner: eth::PtpClock<ETH>) -> Self {
        // Embassy only enables receive timestamps for PTPv2, and there for Sync but not
        // for DelayReq messages. So timestamp all packets instead.
        pac::ETH
            .ethernet_mac()
            .mactscr()
            .modify(|w| w.set_tsenall(true));

        Self { inner }
    }

    /// Output a 1 Hz square wave running on this clock, to compare it with
    /// other clocks
    pub fn enable_pps(&self, pin: Peri<'static, PB5>) {
        // In the digital rollover mode used by embassy, 1 selects 1 Hz with a duty
        // cycle of about 50%. 0 would be 1 Hz as well, but with very short pulses.
        pac::ETH
            .ethernet_mac()
            .macppscr()
            .modify(|w| w.set_ppscmd(1));

        let mut pin = Flex::new(pin);
        pin.set_as_af_unchecked(11, AfType::output(OutputType::PushPull, Speed::VeryHigh));
        // Dropping the pin would disconnect it
        core::mem::forget(pin);
    }
}

/// Convert the timestamp of a packet, which is in the time of the [`PtpClock`]
pub fn packet_time(timestamp: driver::Timestamp) -> Time {
    Time::from_nanos(u64::from(timestamp.seconds) * NANOS_PER_SEC + u64::from(timestamp.nanos()))
}

fn to_nanos(timestamp: Timestamp) -> u64 {
    u64::from(timestamp.seconds()) * NANOS_PER_SEC + u64::from(timestamp.nanos())
}

fn from_nanos(nanos: u64) -> Timestamp {
    Timestamp::from_seconds_and_nanos(
        (nanos / NANOS_PER_SEC) as u32,
        (nanos % NANOS_PER_SEC) as u32,
    )
}

impl statime::Clock for PtpClock {
    type Error = core::convert::Infallible;

    fn now(&self) -> Time {
        Time::from_nanos(to_nanos(self.inner.now()))
    }

    fn step_clock(&mut self, offset: Duration) -> Result<Time, Self::Error> {
        const MAX: i128 = (u32::MAX as i128 + 1) * NANOS_PER_SEC as i128 - 1;

        // Not using `offset_time`, as embassy does not write negative offsets in the
        // complement form the hardware needs. The time that passes between reading and
        // setting the clock is lost, but that is well below a microsecond and gets
        // corrected by the filter.
        critical_section::with(|_| {
            let now = i128::from(to_nanos(self.inner.now()));
            let new = (now + offset.nanos_rounded()).clamp(0, MAX);
            self.inner.set_time(from_nanos(new as u64));
        });

        defmt::info!("Stepped clock by {} ns", offset.nanos_rounded());

        Ok(self.now())
    }

    fn set_frequency(&mut self, ppm: f64) -> Result<Time, Self::Error> {
        let addend = f64::from(self.inner.nominal_addend()) * (1.0 + ppm / 1_000_000.0);
        // This cast saturates
        self.inner.set_addend((addend + 0.5) as u32);

        Ok(self.now())
    }

    fn set_properties(
        &mut self,
        _time_properties_ds: &TimePropertiesDS,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
}
