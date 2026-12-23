use core::convert::Infallible;

use embassy_futures::select::{select4, Either4};
use embassy_net::{iface::Iface, udp::UdpSocket, Stack};
use embassy_time::Timer;
use rand::{rngs::SmallRng, SeedableRng};
use statime::{
    config::{AcceptableMasterList, PortConfig},
    filters::KalmanFilter,
    port::NoForwardedTLVs,
    time::Duration,
    PtpInstance,
};

use crate::{
    clock::{packet_time, PtpClock},
    port::{Io, TimerName, EVENT_PORT, GENERAL_PORT, PTP_MULTICAST},
    status::{set_status, Status},
};

/// The offset from the master is only reported when its standard deviation is below
/// this. The filter starts with a millisecond, and only gets below this with
/// measurements of both the offset and the network delay.
const MAX_UNCERTAINTY_US: i64 = 50;

/// Why [`run`] could not start
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupError {
    /// The network stack has no space for the two UDP sockets
    NoFreeSocket,
    /// The UDP ports used by PTP, 319 and 320, are not available
    PortInUse,
    /// The PTP multicast group could not be joined
    Multicast,
}

/// Run PTP on an ethernet interface. This only returns if it could not start.
///
/// The interface needs an IPv4 address, and the runner of the network stack has to
/// run in another task. PTP starts once the link is up.
///
/// [`ClockReader::status`](crate::ClockReader::status) tells whether the clock is
/// synchronized, and `instance` has more details about the master. Use a new instance
/// every time, without other ports. The `seed` should be random, it is used to spread
/// out the messages of different devices.
///
/// This takes all transmit timestamps from the network stack, so the rest of the
/// program can not use these.
pub async fn run<A: AcceptableMasterList>(
    stack: Stack<'_>,
    iface: Iface<'_>,
    clock: PtpClock,
    instance: &PtpInstance<KalmanFilter>,
    config: PortConfig<A>,
    seed: u64,
) -> Result<Infallible, SetupError> {
    iface
        .join_multicast_group(PTP_MULTICAST)
        .map_err(|_| SetupError::Multicast)?;

    let mut event_socket = UdpSocket::new(stack).map_err(|_| SetupError::NoFreeSocket)?;
    event_socket
        .bind(EVENT_PORT, 0)
        .map_err(|_| SetupError::PortInUse)?;
    let mut general_socket = UdpSocket::new(stack).map_err(|_| SetupError::NoFreeSocket)?;
    general_socket
        .bind(GENERAL_PORT, 0)
        .map_err(|_| SetupError::PortInUse)?;

    log::info!("Waiting for link up.");
    while !iface.is_link_up() {
        Timer::after_millis(100).await;
    }
    log::info!("Link up.");

    let port = instance.add_port(
        config,
        Default::default(),
        clock,
        SmallRng::seed_from_u64(seed),
    );

    let mut io = Io::new(&event_socket, &general_socket);
    let (mut port, actions) = port.end_bmca();
    io.handle_actions(actions);
    io.timers.reset(TimerName::Bmca, instance.bmca_interval());

    loop {
        set_status(Some(Status {
            state: port.port_ds().port_state,
            grandmaster: instance.parent_ds().grandmaster_identity,
            offset_from_master: port
                .port_current_ds_contribution()
                .filter(|estimate| {
                    estimate.offset_uncertainty.is_some_and(|uncertainty| {
                        uncertainty < Duration::from_micros(MAX_UNCERTAINTY_US)
                    })
                })
                .map(|estimate| estimate.offset_from_master),
        }));

        let (timer, deadline) = io.timers.next().expect("the BMCA timer is always running");

        match select4(
            stack.tx_timestamp(),
            event_socket.recv(),
            general_socket.recv(),
            Timer::at(deadline),
        )
        .await
        {
            Either4::First(sent) => {
                if let Some(context) = io.take_context(sent.id) {
                    io.handle_actions(
                        port.handle_send_timestamp(context, packet_time(sent.timestamp)),
                    );
                }
            }
            Either4::Second(Ok((data, meta))) => match meta.meta.timestamp {
                Some(timestamp) => {
                    io.handle_actions(port.handle_event_receive(&data, packet_time(timestamp)))
                }
                None => log::error!("No receive timestamp, dropping event packet"),
            },
            Either4::Third(Ok((data, _))) => io.handle_actions(port.handle_general_receive(&data)),
            Either4::Second(Err(e)) | Either4::Third(Err(e)) => {
                log::error!("Failed to receive a packet because: {e:?}")
            }
            Either4::Fourth(()) => {
                io.timers.stop(timer);
                match timer {
                    TimerName::Announce => {
                        io.handle_actions(port.handle_announce_timer(&mut NoForwardedTLVs))
                    }
                    TimerName::Sync => io.handle_actions(port.handle_sync_timer()),
                    TimerName::DelayRequest => io.handle_actions(port.handle_delay_request_timer()),
                    TimerName::AnnounceReceipt => {
                        io.handle_actions(port.handle_announce_receipt_timer())
                    }
                    TimerName::FilterUpdate => io.handle_actions(port.handle_filter_update_timer()),
                    TimerName::Bmca => {
                        let mut bmca_port = port.start_bmca();
                        instance.bmca(&mut [&mut bmca_port]);
                        let (running_port, actions) = bmca_port.end_bmca();
                        port = running_port;
                        io.handle_actions(actions);
                        io.timers.reset(TimerName::Bmca, instance.bmca_interval());
                    }
                }
            }
        }
    }
}
