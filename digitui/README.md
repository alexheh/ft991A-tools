# digitui

Terminal decoder (Rust, ratatui) for RTTY, PSK31, PSK63, CW and Olivia. Receive only.

Audio comes from the same PipeWire/Pulse source QSSTV uses, `qsstv_rx.monitor`
(created by `qsstv-ft991a/qsstv_sink.sh`; if the sink is missing, digitui runs `qsstv_sink.sh up` itself from a
`qsstv-ft991a` checkout next to this one, or from the path in `DIGITUI_SINK_SCRIPT`).
Several programs can read the monitor at once, so digitui can run next to QSSTV.

```
cargo build --release
./target/release/digitui                       # live, RTTY at 2210 Hz
./target/release/digitui --mode psk31 --freq 1000
./target/release/digitui --decode rec.wav --mode rtty --freq 1700   # offline, prints text
```
`--mode all` (Tab to the ALL mode) decodes every carrier in view at once. It finds steady narrow carriers (up to 12) and decodes each one: keyed tones as CW, steady carriers as PSK31 (BPSK31 with AFC). Lines are tagged with the audio frequency and kind, e.g. `2001 CW CQ Q1ABC`. Text is held back until a channel yields a plausible word, and weak spurs next to a strong signal are ignored. RTTY/PSK63/Olivia still need a manual tune.

Options: `--source NAME` (or `DIGITUI_SOURCE`), `--mode`, `--freq`, `--shift`, `--baud`, `--reverse`, `--squelch`.
Decoded lines are appended to `digitui_log.txt` (override with `DIGITUI_LOG`). Needs `parec`/`pactl`.

## Transmit
Off by default. Start with `--tx` to enable it: `digitui --tx --mode psk31 --freq 1000`. In CW, PSK31, PSK63 and RTTY
(not Olivia or ALL) press `t`, type the text, Enter to review, then `y` to transmit; any other key cancels. `Esc` aborts a
transmission immediately and unkeys, and quitting unkeys too. Transmissions over 90 s are refused.

- **PTT** is the RTS line of the serial port in `--ptt` / `DIGITUI_PTT` (default: the CP2105 `if01` port found in
  `/dev/serial/by-id`, the same one QSSTV uses; name it yourself if you have more than one CP2105). The port is opened once at start-up and RTS is cleared immediately, because opening a serial port asserts
  RTS: expect at most a momentary key-down with no audio when digitui starts.
- **Audio** goes to the `qsstv_tx` sink (`--tx-sink`), which the loopback feeds to the radio. The peak level is
  `--tx-level` (default 0.25). Set the output power on the radio, keep the ALC at zero and the power low for PSK31.
- CW speed `--wpm` (default 20); the tone is the current frequency. RTTY uses the current shift/baud/reverse.
- Do not transmit from digitui and QSSTV at the same moment. Identify with your callsign as your licence requires.
- Sent text is shown as `TX> ...` and logged with a `TX` tag.

## Keys
| key | action |
|---|---|
| Tab / m, S-Tab / M | next / previous mode |
| ← → , Shift ← →, ↑ ↓ | tune ±1, ±10, ±100 Hz |
| mouse click on waterfall | tune (RTTY: click the lower tone) |
| a | auto-tune (RTTY: finds tone pair for current shift; others: strongest carrier) |
| s / b / r / u | RTTY shift (170/425/850); b = RTTY baud (45.45/50/75/100) or Olivia preset (32/1000, 16/500, 8/250, ...); reverse; unshift-on-space |
| f | PSK AFC |
| [ ] | squelch (tone power / total input power) |
| z | zoom waterfall to ±300 Hz |
| x | clear text, q quit |

RTTY frequency is the centre of the pair; mark is the lower tone (AFSK on USB), `r` swaps.
Radio: DATA/USB mode as for QSSTV (FT-991A: DATA MODE = OTHERS, DATA IN SELECT = REAR, DATA PORT SELECT = USB).

## Layout
Olivia (`olivia.rs`) is a port of the algorithm in fldigi/Jalocha's `pj_mfsk.h` (Walsh-Hadamard FEC, brute-force block/frequency sync, ~7 s output delay on 32/1000); `--olivia 16/500` selects a preset.

`audio.rs` parec capture · `engine.rs` decoder thread, settings, auto-tune · `dsp.rs` NCO/FFT/peak finding ·
`rtty.rs` `psk.rs` `cw.rs` `olivia.rs` decoders (implement the `Decoder` trait to add a mode) · `tests.rs` synthesises
signals with noise and checks decoding (`cargo test`).
