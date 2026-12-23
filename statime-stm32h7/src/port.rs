use embassy_net::{
    udp::{UdpMetadata, UdpSocket},
    wire::{Ipv4Addr, SocketAddr},
};
use embassy_time::{Duration, Instant};
use statime::port::{PortAction, PortActionIterator, TimestampContext};

pub const PTP_MULTICAST: Ipv4Addr = Ipv4Addr::new(224, 0, 1, 129);
pub const EVENT_PORT: u16 = 319;
pub const GENERAL_PORT: u16 = 320;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum TimerName {
    Announce,
    Sync,
    DelayRequest,
    AnnounceReceipt,
    FilterUpdate,
    Bmca,
}

/// The deadlines of all timers
pub struct Timers([Option<Instant>; Self::ALL.len()]);

impl Timers {
    const ALL: [TimerName; 6] = [
        TimerName::Announce,
        TimerName::Sync,
        TimerName::DelayRequest,
        TimerName::AnnounceReceipt,
        TimerName::FilterUpdate,
        TimerName::Bmca,
    ];

    pub fn reset(&mut self, timer: TimerName, duration: core::time::Duration) {
        let duration = Duration::from_micros(duration.as_micros() as u64);
        self.0[timer as usize] = Some(Instant::now() + duration);
    }

    /// The timer that expires next, and when
    pub fn next(&self) -> Option<(TimerName, Instant)> {
        Self::ALL
            .into_iter()
            .filter_map(|timer| Some((timer, self.0[timer as usize]?)))
            .min_by_key(|(_, deadline)| *deadline)
    }

    pub fn stop(&mut self, timer: TimerName) {
        self.0[timer as usize] = None;
    }
}

/// Contexts of sent packets, for which the send timestamp is not yet known
///
/// A timestamp might never arrive, in that case the context is overwritten by a
/// later packet.
struct PendingTimestamps {
    contexts: [Option<(u32, TimestampContext)>; 8],
    next_id: u32,
}

/// Performs the actions requested by statime
pub struct Io<'a> {
    pub timers: Timers,
    event_socket: &'a UdpSocket<'static>,
    general_socket: &'a UdpSocket<'static>,
    pending: PendingTimestamps,
}

impl<'a> Io<'a> {
    pub fn new(
        event_socket: &'a UdpSocket<'static>,
        general_socket: &'a UdpSocket<'static>,
    ) -> Self {
        Self {
            timers: Timers([None; Timers::ALL.len()]),
            event_socket,
            general_socket,
            pending: PendingTimestamps {
                contexts: [const { None }; 8],
                next_id: 0,
            },
        }
    }

    /// Get the context of the packet a send timestamp belongs to
    pub fn take_context(&mut self, id: u32) -> Option<TimestampContext> {
        let slot = &mut self.pending.contexts[id as usize % 8];
        slot.take_if(|(pending_id, _)| *pending_id == id)
            .map(|(_, context)| context)
    }

    pub fn handle_actions(&mut self, actions: PortActionIterator<'_>) {
        for action in actions {
            match action {
                PortAction::SendEvent { context, data, .. } => self.send_event(context, data),
                PortAction::SendGeneral { data, .. } => {
                    let to = SocketAddr::from((PTP_MULTICAST, GENERAL_PORT));
                    if let Err(e) = self.general_socket.try_send_slice(data, to) {
                        defmt::error!("Failed to send general packet, because: {}", e);
                    }
                }
                PortAction::ResetAnnounceTimer { duration } => {
                    self.timers.reset(TimerName::Announce, duration)
                }
                PortAction::ResetSyncTimer { duration } => {
                    self.timers.reset(TimerName::Sync, duration)
                }
                PortAction::ResetDelayRequestTimer { duration } => {
                    self.timers.reset(TimerName::DelayRequest, duration)
                }
                PortAction::ResetAnnounceReceiptTimer { duration } => {
                    self.timers.reset(TimerName::AnnounceReceipt, duration)
                }
                PortAction::ResetFilterUpdateTimer { duration } => {
                    self.timers.reset(TimerName::FilterUpdate, duration)
                }
                // Single port implementation, so no need to forward TLVs
                PortAction::ForwardTLV { .. } => {}
            }
        }
    }

    fn send_event(&mut self, context: TimestampContext, data: &[u8]) {
        let id = self.pending.next_id;
        self.pending.next_id = id.wrapping_add(1);

        let mut to = UdpMetadata::from(SocketAddr::from((PTP_MULTICAST, EVENT_PORT)));
        to.meta.id = id;
        to.meta.request_timestamp = true;

        match self.event_socket.try_send_slice(data, to) {
            Ok(()) => self.pending.contexts[id as usize % 8] = Some((id, context)),
            Err(e) => defmt::error!("Failed to send event packet, because: {}", e),
        }
    }
}
