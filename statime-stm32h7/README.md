# Statime STM32H7

This is an example program for running the statime PTP stack on a NUCLEO-H753ZI using hardware timestamping.

It uses [embassy](https://embassy.dev) as its executor, network stack and hardware abstraction layer.
For the STM32F7 see `statime-stm32`.

The network and PTP settings are constants at the top of `src/main.rs`. By default it uses PTPv1 and the address 10.0.0.2/24.

To flash the program and see its logs:

```
cargo run --release
```

PB5 outputs a 1 Hz square wave that runs on the clock that is being synchronized.

PTP support is not part of an embassy release yet, so this uses a fixed git revision.
