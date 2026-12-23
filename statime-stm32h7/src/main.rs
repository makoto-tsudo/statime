#![no_main]
#![no_std]

use defmt::unwrap;
use defmt_rtt as _;
use embassy_executor::Spawner;
use embassy_futures::select::{select4, Either4};
use embassy_net::{
    udp::UdpSocket,
    wire::{IpCidr, Ipv4Addr},
    Stack, StackStorage, StaticPool,
};
use embassy_stm32::{
    bind_interrupts,
    eth::{self, Ethernet, GenericPhy, PacketQueue, Sma},
    peripherals::{ETH, ETH_SMA, RNG},
    rng::{self, Rng},
    uid,
};
use embassy_time::Timer;
use panic_probe as _;
use rand::{rngs::SmallRng, SeedableRng};
use static_cell::{ConstStaticCell, StaticCell};
use statime::{
    config::{
        AcceptAnyMaster, ClockIdentity, ClockQuality, DelayMechanism, InstanceConfig, PortConfig,
        ProtocolVersion, PtpMinorVersion, SdoId, TimePropertiesDS, TimeSource,
    },
    filters::KalmanFilter,
    port::NoForwardedTLVs,
    time::{Duration, Interval},
    PtpInstance,
};

use crate::{
    port::{Io, TimerName, EVENT_PORT, GENERAL_PORT, PTP_MULTICAST},
    ptp_clock::{packet_time, PtpClock},
};

mod port;
mod ptp_clock;

// Network and PTP settings
const IP_ADDRESS: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 2);
const PREFIX_LENGTH: u8 = 24;
const PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::PTPv1;
/// Below 128 announces this clock as preferred master when using PTPv1
const PRIORITY_1: u8 = 128;
const SLAVE_ONLY: bool = false;
/// 0.25 seconds
const SYNC_INTERVAL: Interval = Interval::from_log_2(-2);

bind_interrupts!(struct Irqs {
    ETH => eth::InterruptHandler<ETH>;
    HASH_RNG => rng::InterruptHandler<RNG>;
});

type Device = Ethernet<'static, ETH, GenericPhy<Sma<'static, ETH_SMA>>>;

#[embassy_executor::task]
async fn net_task(mut runner: embassy_net::Runner<'static>) -> ! {
    runner.run().await
}

fn clock_config() -> embassy_stm32::Config {
    use embassy_stm32::{rcc::*, time::Hertz};

    let mut config = embassy_stm32::Config::default();
    // On the NUCLEO-H753ZI the ST-LINK provides an 8 MHz clock. The internal
    // oscillator is too inaccurate for PTP.
    config.rcc.hse = Some(Hse {
        freq: Hertz(8_000_000),
        mode: HseMode::Bypass,
    });
    config.rcc.hsi48 = Some(Default::default()); // needed for the RNG
    config.rcc.pll1 = Some(Pll {
        source: PllSource::Hse,
        prediv: PllPreDiv::Div2,
        mul: PllMul::Mul200,
        fracn: None,
        divp: Some(PllDiv::Div2),
        divq: None,
        divr: None,
    });
    config.rcc.sys = Sysclk::Pll1P; // 400 MHz
    config.rcc.ahb_pre = AHBPrescaler::Div2; // 200 MHz, also runs the PTP clock
    config.rcc.apb1_pre = APBPrescaler::Div2; // 100 MHz
    config.rcc.apb2_pre = APBPrescaler::Div2; // 100 MHz
    config.rcc.apb3_pre = APBPrescaler::Div2; // 100 MHz
    config.rcc.apb4_pre = APBPrescaler::Div2; // 100 MHz
    config.rcc.voltage_scale = VoltageScale::Scale1;
    config
}

/// Generate a mac based on the UID of the chip.
///
/// *Note: This is not the proper way to do it.
/// You're supposed to buy a mac address or buy a phy that includes a mac and
/// use that one*
fn generate_mac_address() -> [u8; 6] {
    // FNV-1a
    let hash = uid::uid()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    let [a, b, c, d, e, ..] = hash.to_le_bytes();

    // Unicast, locally administered
    [0x02, a, b, c, d, e]
}

#[embassy_executor::main]
async fn main(spawner: Spawner) -> ! {
    let p = embassy_stm32::init(clock_config());

    // Forward the logs of statime. Its debug logs contain several lines per packet.
    log_to_defmt::setup();
    log::set_max_level(log::LevelFilter::Info);

    let mut rng = Rng::new(p.RNG, Irqs);
    let mut seed = [0; 8];
    rng.blocking_fill_bytes(&mut seed);
    let seed = u64::from_le_bytes(seed);

    // Setup ethernet. These are the pins used on the NUCLEO-H753ZI.
    let mac_address = generate_mac_address();
    defmt::info!("MAC address: {=[u8]:02x}", mac_address);

    // Every received packet uses two descriptors, the second one for its timestamp
    static PACKETS: StaticCell<PacketQueue<8, 16>> = StaticCell::new();
    let mut device = unwrap!(Ethernet::new(
        PACKETS.init(PacketQueue::new()),
        p.ETH,
        p.PA1,  // ref_clk
        p.PA7,  // CRS_DV
        p.PC4,  // RX_D0
        p.PC5,  // RX_D1
        p.PG13, // TX_D0
        p.PB13, // TX_D1
        p.PG11, // TX_EN
        mac_address,
        p.ETH_SMA,
        p.PA2, // mdio
        p.PC1, // mdc
        Irqs,
    ));

    let clock = PtpClock::new(device.start_ptp(Default::default()));
    clock.enable_pps(p.PB5);

    // Setup network stack. The DMA needs buffers of which the size and alignment are
    // multiples of 8 bytes.
    static STACK: StaticCell<StackStorage> = StaticCell::new();
    static POOL: ConstStaticCell<StaticPool<1520, 40, 8>> = ConstStaticCell::new(StaticPool::new());
    static DEVICE: StaticCell<Device> = StaticCell::new();
    let (stack, runner) = Stack::new(STACK.init(StackStorage::new()), POOL.take(), seed);
    let iface = unwrap!(stack.add_iface_borrowed(DEVICE.init(device)));
    unwrap!(iface.add_ip_addr(IpCidr::new(IP_ADDRESS.into(), PREFIX_LENGTH)));
    unwrap!(iface.join_multicast_group(PTP_MULTICAST));

    let mut event_socket = unwrap!(UdpSocket::new(stack));
    unwrap!(event_socket.bind(EVENT_PORT, 0));
    let mut general_socket = unwrap!(UdpSocket::new(stack));
    unwrap!(general_socket.bind(GENERAL_PORT, 0));

    spawner.spawn(unwrap!(net_task(runner)));

    defmt::info!("Waiting for link up.");
    while !iface.is_link_up() {
        Timer::after_millis(100).await;
    }
    defmt::info!("Link up.");

    // Setup statime
    let instance = PtpInstance::<KalmanFilter>::new(
        InstanceConfig {
            clock_identity: ClockIdentity::from_mac_address(mac_address),
            priority_1: PRIORITY_1,
            priority_2: 128,
            domain_number: 0,
            slave_only: SLAVE_ONLY,
            sdo_id: SdoId::default(),
            path_trace: false,
            clock_quality: ClockQuality::default(),
        },
        TimePropertiesDS::new_arbitrary_time(false, false, TimeSource::InternalOscillator),
    );

    let port = instance.add_port(
        PortConfig {
            acceptable_master_list: AcceptAnyMaster,
            delay_mechanism: DelayMechanism::E2E {
                interval: Interval::from_log_2(0),
            },
            announce_interval: Interval::from_log_2(1),
            announce_receipt_timeout: 3,
            sync_interval: SYNC_INTERVAL,
            master_only: false,
            delay_asymmetry: Duration::ZERO,
            minor_ptp_version: PtpMinorVersion::One,
            protocol_version: PROTOCOL_VERSION,
        },
        Default::default(),
        clock,
        SmallRng::seed_from_u64(seed),
    );

    let mut io = Io::new(&event_socket, &general_socket);
    let (mut port, actions) = port.end_bmca();
    io.handle_actions(actions);
    io.timers.reset(TimerName::Bmca, instance.bmca_interval());

    loop {
        let (timer, deadline) = unwrap!(io.timers.next());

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
                None => defmt::error!("No receive timestamp, dropping event packet"),
            },
            Either4::Third(Ok((data, _))) => io.handle_actions(port.handle_general_receive(&data)),
            Either4::Second(Err(e)) | Either4::Third(Err(e)) => {
                defmt::error!("Failed to receive a packet because: {}", e)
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
