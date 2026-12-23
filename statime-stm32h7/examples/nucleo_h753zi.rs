#![no_main]
#![no_std]

use defmt::unwrap;
use defmt_rtt as _;
use embassy_executor::Spawner;
use embassy_net::{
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
use static_cell::{ConstStaticCell, StaticCell};
use statime_stm32h7::{
    statime::{
        config::{
            AcceptAnyMaster, ClockIdentity, ClockQuality, DelayMechanism, InstanceConfig,
            PortConfig, ProtocolVersion, PtpMinorVersion, SdoId, TimePropertiesDS, TimeSource,
        },
        filters::KalmanFilter,
        time::{Duration, Interval},
        PtpInstance,
    },
    ClockReader, PtpClock,
};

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

/// Show the time and state of the PTP clock once in a while
#[embassy_executor::task]
async fn time_task(clock: ClockReader) -> ! {
    loop {
        Timer::after_secs(10).await;
        defmt::info!("PTP time: {} ns", clock.now_nanos());
        if let Some(status) = clock.status() {
            defmt::info!(
                "{}, offset from master: {} ns, frequency: {} ppm",
                defmt::Debug2Format(&status.state),
                status
                    .offset_from_master
                    .map(|offset| offset.nanos_rounded() as i64),
                clock.frequency(),
            );
        }
    }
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

    spawner.spawn(unwrap!(net_task(runner)));

    // The rest of the program can use this to read the synchronized time
    let reader = clock.reader();
    spawner.spawn(unwrap!(time_task(reader)));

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

    let port_config = PortConfig {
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
    };

    let Err(e) = statime_stm32h7::run(stack, iface, clock, &instance, port_config, seed).await;
    defmt::panic!("Failed to start PTP: {}", defmt::Debug2Format(&e));
}
