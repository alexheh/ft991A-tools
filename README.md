# ft991A-tools

Linux digital mode tools for the Yaesu FT-991A over USB.

- `ft8tui/` – FT8 terminal app
- `ft8/` – FT8 command-line scripts
- `digitui/` – RTTY, PSK, CW and Olivia terminal app ([docs](digitui/README.md))

## Setup
Needs Rust, `ffmpeg`, Hamlib `rigctl` (radio on `/dev/ttyUSB0`) and
[ft8_lib](https://github.com/kgoba/ft8_lib) cloned and built in `ft8/ft8_lib/`.
Copy `ft8/asoundrc.example` to `~/.asoundrc`.

Radio menu: DATA MODE = OTHERS, DATA IN SELECT = REAR, DATA PORT SELECT = USB, CAT RATE = 38400.

## Run
Close QSSTV, then:
```
cd ft8tui && cargo run --release
```
It asks for your callsign and grid on first start (change with `s` / `g`).
