#!/usr/bin/env bash
# Live FT8 decoder for the FT-991A (USB audio) using ft8_lib.
#
# Usage: ft8live.sh [-f FREQ_HZ] [-l LOGFILE] [-q]
#   -f  set the radio dial frequency first via CAT (default: leave it alone)
#   -l  log file (default: <script dir>/ft8_log.txt)
#   -q  don't print to the terminal, only log
# Stop with Ctrl-C. Needs the computer clock to be accurate (use NTP).

set -u
DIR="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
DECODER="$DIR/ft8_lib/decode_ft8"
DEV="${FT8_DEVICE:-usbstream:CARD=CODEC}"      # radio's USB audio (see ~/.asoundrc)
RIG=(rigctl -m 1035 -r /dev/ttyUSB0 -s 38400)
LOG="$DIR/ft8_log.txt"
QUIET=0
FREQ=""

while getopts "f:l:q" o; do
  case $o in
    f) FREQ="$OPTARG" ;;
    l) LOG="$OPTARG" ;;
    q) QUIET=1 ;;
    *) sed -n '2,9p' "$0"; exit 1 ;;
  esac
done

[ -x "$DECODER" ] || { echo "Decoder not found: $DECODER" >&2; exit 1; }
if pgrep -x qsstv >/dev/null; then
  echo "QSSTV is running and holds the radio's audio. Close it first." >&2; exit 1
fi

if [ -n "$FREQ" ]; then
  "${RIG[@]}" F "$FREQ" || echo "warning: could not set frequency" >&2
fi
# Make sure we're not transmitting
[ "$("${RIG[@]}" t 2>/dev/null)" = "0" ] || echo "warning: radio reports PTT on or unreachable" >&2

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"; kill 0 2>/dev/null; echo; echo "Stopped. Log: $LOG"' EXIT INT TERM
touch "$LOG"
echo "Listening for FT8 on $("${RIG[@]}" f 2>/dev/null) Hz. Logging to $LOG. Ctrl-C to stop."

decode_slot() {   # $1 = wav file, $2 = slot start epoch
  local wav="$1" slot="$2" stamp freq
  stamp="$(date -u -d "@$slot" '+%Y-%m-%d %H:%M:%S')"
  freq="$("${RIG[@]}" f 2>/dev/null)"
  "$DECODER" "$wav" 2>/dev/null \
    | awk -v ts="$stamp" -v fq="${freq:-0}" '$1 ~ /^[0-9]{6}$/ && $5=="~" {
        msg=""; for(i=6;i<=NF;i++) msg = msg (i>6?" ":"") $i
        printf "%s UTC  %s Hz  SNR %s  dt %s  +%s Hz  %s\n", ts, fq, $2, $3, $4, msg }' \
    | tee -a "$LOG" | { if [ "$QUIET" = 1 ]; then cat >/dev/null; else cat; fi; }
  rm -f "$wav"
}

while true; do
  now=$(date +%s); next=$(( (now/15 + 1) * 15 ))
  sleep "$(awk -v a="$next" -v b="$(date +%s.%N)" 'BEGIN{print a-b}')"
  wav="$TMP/slot_$next.wav"
  ffmpeg -hide_banner -loglevel error -y -f alsa -ar 48000 -ac 2 -i "$DEV" -t 14.8 \
         -ac 1 -ar 12000 -fflags +bitexact -flags:a +bitexact -map_metadata -1 "$wav" \
    || { echo "Recording failed (is another program using the radio's audio?)" >&2; sleep 5; continue; }
  decode_slot "$wav" "$next" &     # decode in the background so the next slot isn't missed
done
