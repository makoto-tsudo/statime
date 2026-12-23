# Statime STM32H7

A library for running the statime PTP stack on the STM32H7 using hardware timestamping, with an example program for the NUCLEO-H753ZI.

It uses [embassy](https://embassy.dev) as its executor, network stack and hardware abstraction layer.
For the STM32F7 see `statime-stm32`.

## Running the example

The network and PTP settings are constants at the top of `examples/nucleo_h753zi.rs`. By default it uses PTPv1 and the address 10.0.0.2/24.

To flash the program and see its logs, run this in the `statime-stm32h7` directory:

```
cargo run --release --example nucleo_h753zi
```

PB5 outputs a 1 Hz square wave that runs on the clock that is being synchronized.

## Using the library

PTP support is not part of an embassy release yet, so this uses a fixed git revision. Your program has to use the same one for all embassy crates, and selects the chip:

```toml
[dependencies]
statime-stm32h7 = { git = "https://github.com/makoto-tsudo/statime", branch = "feature/ptpv1-master" }
embassy-stm32 = { git = "https://github.com/embassy-rs/embassy", rev = "5d6862bcc2b428c63ebfbea0dd0fc40eff5cf64f", features = ["stm32h753zi", "time-driver-tim2"] }
```

After setting up ethernet and the network stack, run PTP in one of your tasks:

```rust
let clock = PtpClock::new(device.start_ptp(Default::default()));
let reader = clock.reader();
// ...
statime_stm32h7::run(stack, iface, clock, &instance, port_config, seed).await
```

The `reader` gives the rest of the program access to the synchronized time. Its `status` tells whether the board is master or slave and how far it is off, so that the program can wait until the clock is usable.
The example shows the complete setup, and `src/lib.rs` lists the requirements for the memory and buffers.
Your program needs its own `memory.x` and linker arguments, see `memory.x` and `.cargo/config.toml`.

## Testing against Linux

The `linux` directory has configurations for running `statime-linux` as the only other clock on the network:

- `linux/statime-master.toml`: Linux is the master, and the board should become slave
- `linux/statime-slave.toml`: Linux is the slave, and the board should become master

Set `interface` in these to the network interface connected to the board. Then, from the root of the repository:

```
cargo build --release -p statime-linux
sudo ip addr add 10.0.0.1/24 dev <interface>
sudo ./target/release/statime -c statime-stm32h7/linux/statime-master.toml
```

The slave logs a `Measurement` for each message it uses, and its `offset` should settle around zero.
