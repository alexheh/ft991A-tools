#!/usr/bin/env bash
# Send one FT8 message (WAV from gen_ft8) through the FT-991A at the next 15 s slot.
# Usage: ft8tx.sh WAV [VOLUME 0-1, default 0.25]
# Keys the radio over CAT, plays the audio, always unkeys. Aborts on high ALC/power.
set -u
WAV="$1"; VOL="${2:-0.25}"
DEV="${FT8_DEVICE:-usbstream:CARD=CODEC}"
RIG=(rigctl -m 1035 -r /dev/ttyUSB0 -s 38400)
LEAD=0.68            # gen_ft8 audio starts ~1.18 s into the file; FT8 wants ~0.5 s
MON="$(mktemp)"

unkey() {
  for i in 1 2 3 4 5 6; do
    "${RIG[@]}" T 0 >/dev/null 2>&1
    [ "$("${RIG[@]}" t 2>/dev/null)" = "0" ] && { echo "Radio unkeyed (receive)."; return 0; }
    sleep 0.3
  done
  echo "!!! COULD NOT CONFIRM UNKEY - check the radio, press its PTT/MOX off !!!" >&2; return 1
}
cleanup() { kill "$MONPID" "$PLAYPID" 2>/dev/null; unkey; rm -f "$MON"; }
trap cleanup EXIT INT TERM
MONPID=""; PLAYPID=""

pgrep -x qsstv >/dev/null && { echo "QSSTV running, close it." >&2; exit 1; }
pgrep -f 'bin/ft8l[i]ve|ft8l[i]ve\.sh' >/dev/null && { echo "ft8live running, stop it." >&2; exit 1; }
[ "$("${RIG[@]}" t 2>/dev/null)" = "0" ] || { echo "Radio is not in receive, aborting." >&2; exit 1; }

[ -z "${FT8_FAST:-}" ] && echo "Freq $("${RIG[@]}" f 2>/dev/null) Hz  Mode $("${RIG[@]}" m 2>/dev/null | head -1)  Power setting $("${RIG[@]}" l RFPOWER 2>/dev/null)  Volume $VOL"

now=$(date +%s.%N)
B="${FT8_SLOT:-$(awk -v n="$now" 'BEGIN{b=int(n/15)*15+15; if (b-n<5) b+=15; print b}')}"
echo "Transmitting at slot $(date -u -d @"$B" +%H:%M:%S) UTC"
sleep "$(awk -v b="$B" -v n="$(date +%s.%N)" 'BEGIN{d=b-n-1.2; print (d>0?d:0)}')"

"${RIG[@]}" T 1 || { echo "Could not key radio" >&2; exit 1; }
sleep "$(awk -v b="$B" -v l="$LEAD" -v n="$(date +%s.%N)" 'BEGIN{d=b-l-n; print (d>0?d:0)}')"
ffmpeg -hide_banner -loglevel error -y -i "$WAV" -af "volume=$VOL" -ac 2 -ar 48000 -f alsa "$DEV" &
PLAYPID=$!

# Meter monitor: abort on high ALC or output power
(
  while kill -0 "$PLAYPID" 2>/dev/null; do
    alc=$("${RIG[@]}" l ALC 2>/dev/null); pwr=$("${RIG[@]}" l RFPOWER_METER 2>/dev/null); swr=$("${RIG[@]}" l SWR 2>/dev/null)
    echo "$(date -u +%T) ALC=$alc PWR=$pwr SWR=$swr" | tee -a "$MON"
    awk -v a="${alc:-0}" -v p="${pwr:-0}" -v s="${swr:-1}" 'BEGIN{exit !(a>0.9 || p>0.30 || (p>0.02 && s>3))}' && { echo "ABORT: meters too high" | tee -a "$MON"; kill "$PLAYPID" 2>/dev/null; break; }
    sleep 1.5
  done
) &
MONPID=$!
wait "$PLAYPID"
sleep 0.3
echo "Done. Meter log:"; cat "$MON"
