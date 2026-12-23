use core::cell::Cell;

use critical_section::Mutex;
use statime::{config::ClockIdentity, observability::port::PortState, time::Duration};

/// What [`run`](crate::run) is doing, see [`ClockReader::status`](crate::ClockReader::status)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    /// Whether this is currently a master or a slave, among others.
    ///
    /// As master, the clock of this device is the reference for the network.
    pub state: PortState,
    /// The clock that is the source of the time. This can be this device, also
    /// when it is not a master (yet).
    pub grandmaster: ClockIdentity,
    /// Estimate of how far this clock is ahead of the master.
    ///
    /// Only available as slave, and once enough measurements of both this and the
    /// network delay have made it accurate to some 10 microseconds. So it is `None`
    /// again after changing to another master.
    pub offset_from_master: Option<Duration>,
}

// There is only one ethernet peripheral, so these all belong to the same clock
static STATUS: Mutex<Cell<Option<Status>>> = Mutex::new(Cell::new(None));
static FREQUENCY: Mutex<Cell<f64>> = Mutex::new(Cell::new(0.0));

pub(crate) fn status() -> Option<Status> {
    critical_section::with(|cs| STATUS.borrow(cs).get())
}

pub(crate) fn set_status(status: Option<Status>) {
    critical_section::with(|cs| STATUS.borrow(cs).set(status));
}

pub(crate) fn frequency() -> f64 {
    critical_section::with(|cs| FREQUENCY.borrow(cs).get())
}

pub(crate) fn set_frequency(ppm: f64) {
    critical_section::with(|cs| FREQUENCY.borrow(cs).set(ppm));
}
