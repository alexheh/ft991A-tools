#!/usr/bin/env bash
# Send one FT8 CQ, then listen and show anyone who answers.
#
# Usage: ft8cq.sh [-f FREQ_HZ] [-a AUDIO_HZ] [-v VOLUME] [-n LISTEN_SLOTS] [-d]
#   -f  dial frequency in Hz (default: leave the radio where it is)
#   -a  audio frequency of your signal in Hz (default 800)
#   -v  audio drive 0-1 (default 0.9)
#   -n  number of 15 s slots to listen afterwards (default 4)
#   -d  dry run: don't transmit, only listen/decode (for testing)
# Replies (messages containing your callsign) are marked and saved to ft8_log.txt.
# Set these once with: ft8cq.py --set-call YOURCALL --set-grid YOURGRID
# (or press s and g in ft8tui).

set -u
DIR="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
CONF="${XDG_CONFIG_HOME:-$HOME/.config}/ft991a-ft8"
CALL=""; [ -r "$CONF/callsign" ] && read -r CALL < "$CONF/callsign"
CALL="${CALL^^}"
[[ $CALL =~ ^[A-Z0-9]{1,2}[0-9][A-Z]{1,3}(/[PR])?$ && ! $CALL =~ ^[0-9]{2} ]] || CALL=""
GRID=""; [ -r "$CONF/grid" ] && read -r GRID < "$CONF/grid"
GRID="${GRID^^}"
[[ $GRID =~ ^[A-R]{2}[0-9]{2}([A-X]{2})?$ && ${GRID:0:4} != RR73 ]] || GRID=""
GRID="${GRID:0:4}"
FREQ=""; AUDIO=800; VOL=0.9; N=4; DRY=0
DEV="${FT8_DEVICE:-usbstream:CARD=CODEC}"
RIG=(rigctl -m 1035 -r /dev/ttyUSB0 -s 38400)
LOG="$DIR/ft8_log.txt"

while getopts "f:a:v:n:d" o; do
  case $o in f) FREQ="$OPTARG";; a) AUDIO="$OPTARG";; v) VOL="$OPTARG";; n) N="$OPTARG";; d) DRY=1;;
            *) sed -n '2,13p' "$0"; exit 1;; esac
done

if [ -z "$CALL" ] || [ -z "$GRID" ]; then
  [ "$DRY" = 1 ] || { echo "Callsign or grid missing. Set with: $DIR/ft8cq.py --set-call YOURCALL --set-grid YOURGRID" >&2; exit 1; }
  CALL="${CALL:-N0CALL}"; GRID="${GRID:-AA00}"
fi

pgrep -x qsstv >/dev/null && { echo "QSSTV is running, close it first." >&2; exit 1; }
pgrep -f 'bin/ft8l[i]ve|ft8l[i]ve\.sh' >/dev/null && { echo "ft8live is running, stop it first." >&2; exit 1; }
[ -n "$FREQ" ] && "${RIG[@]}" F "$FREQ"

TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"; kill 0 2>/dev/null' EXIT
cd "$TMP"
"$DIR/ft8_lib/gen_ft8" "CQ $CALL $GRID" cq.wav "$AUDIO" >/dev/null 2>&1 || { echo "Could not generate message" >&2; exit 1; }

# TX slot: next 15 s boundary at least 6 s away. Listening slots follow it.
now=$(date +%s); B=$(( (now/15+1)*15 )); [ $((B-now)) -lt 6 ] && B=$((B+15))
FREQNOW="$("${RIG[@]}" f 2>/dev/null)"
echo "CQ $CALL $GRID on $FREQNOW Hz (+${AUDIO} Hz) at $(date -u -d @$B +%H:%M:%S) UTC; then listening $N slots."

listen() {   # listen for slots B+15 ... in the background so no reply is missed
  for k in $(seq 1 "$N"); do
    s=$((B + 15*k)); sleep "$(awk -v s="$s" -v n="$(date +%s.%N)" 'BEGIN{d=s-n; print (d>0?d:0)}')"
    w="$TMP/l$k.wav"
    ffmpeg -hide_banner -loglevel error -y -f alsa -ar 48000 -ac 2 -i "$DEV" -t 14.8 -ac 1 -ar 12000 \
           -fflags +bitexact -flags:a +bitexact -map_metadata -1 "$w" 2>/dev/null || { echo "listen failed" >&2; continue; }
    ts="$(date -u -d @$s +'%Y-%m-%d %H:%M:%S')"
    "$DIR/ft8_lib/decode_ft8" "$w" 2>/dev/null | awk -v ts="$ts" -v fq="$FREQNOW" -v me="$CALL" '
      $1 ~ /^[0-9]{6}$/ && $5=="~" { m=""; for(i=6;i<=NF;i++) m=m (i>6?" ":"") $i
        line=sprintf("%s UTC  %s Hz  SNR %s  dt %s  +%s Hz  %s", ts, fq, $2, $3, $4, m)
        print line >> "'"$LOG"'"
        if (index(m, me)) print "  >>> REPLY: " line; else n++ }
      END { printf "  [%s] heard %d other message(s)\n", substr(ts,12), n }'
  done
}
listen &
LP=$!

if [ "$DRY" = 1 ]; then
  echo "(dry run, no transmission)"
else
  FT8_SLOT="$B" "$DIR/ft8tx.sh" "$TMP/cq.wav" "$VOL" 2>&1 | grep -E "ABORT|unkey|UNKEY|Could not|Power setting"
fi
wait "$LP"
echo "Done. If someone answered, the line above says REPLY (also in $LOG)."
