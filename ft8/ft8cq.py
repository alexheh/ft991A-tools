#!/usr/bin/env python3
"""Send an FT8 CQ and, if someone answers, complete a basic QSO.

Standard FT8 exchange (we are US, they are X):
  us:   CQ US GRID
  X:    US X <grid>            -> us:  X US <their SNR>
  X:    US X R<report>         -> us:  X US RR73
  X:    US X RR73 / 73         -> us:  X US 73   (end)
We transmit on even slots (B, B+30, ...) and listen on odd slots (B+15, ...).

Usage: ft8cq [-f FREQ_HZ] [-a AUDIO_HZ] [-v VOLUME] [-r CQ_ROUNDS] [-c CALL] [-d] [--no-reply]
       ft8cq [--set-call MYCALL] [--set-grid MYGRID]
  -f  dial frequency in Hz (default: leave radio as is)
  -a  audio frequency of our signal (default 800)
  -v  audio drive 0-1 (default 0.9)
  -r  number of CQs to send, each followed by one listening slot (default 3)
  -c  answer a CQ from this callsign instead of calling CQ (waits up to 8 slots to hear it)
  -d  dry run (no transmissions)
  --no-reply  send the CQ and listen only; never answer anyone
  --set-call  save your callsign (shared with ft8cq.sh and ft8tui) and exit
  --set-grid  save your grid locator (4 or 6 characters; 4 are sent) and exit
Hard limit: 6 transmissions (plus the CQ count) per run. Ctrl-C stops and unkeys the radio.
"""
import argparse, os, re, subprocess, sys, tempfile, time
from datetime import datetime, timezone

NO_CALL, NO_GRID = "N0CALL", "AA00"   # shown in dry runs while nothing is saved
CALL, GRID = NO_CALL, NO_GRID
CONF = os.path.join(os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config"), "ft991a-ft8")
CALL_FILE, GRID_FILE = os.path.join(CONF, "callsign"), os.path.join(CONF, "grid")
HERE = os.path.dirname(os.path.realpath(__file__))
DEC = os.path.join(HERE, "ft8_lib", "decode_ft8")
GEN = os.path.join(HERE, "ft8_lib", "gen_ft8")
TX = os.path.join(HERE, "ft8tx.sh")
LOG = os.path.join(HERE, "ft8_log.txt")
DEV = os.environ.get("FT8_DEVICE", "usbstream:CARD=CODEC")
RIG = ["rigctl", "-m", "1035", "-r", "/dev/ttyUSB0", "-s", "38400"]
MAX_TX = 6

def parse_call(s):
    """Upper-cased callsign if it is a standard FT8 call (optionally /P or /R), else None."""
    c = s.strip().upper()
    ok = re.fullmatch(r"(?![0-9]{2})[A-Z0-9]{1,2}[0-9][A-Z]{1,3}(/[PR])?", c)
    return c if ok else None

def parse_grid(s):
    """4-character locator from a 4 or 6 character one, else None (RR73 means sign-off in FT8)."""
    g = s.strip().upper()
    ok = re.fullmatch(r"[A-R]{2}[0-9]{2}([A-X]{2})?", g)
    return g[:4] if ok and g[:4] != "RR73" else None

def load(path, parse):
    try:
        with open(path) as f: return parse(f.read())
    except (OSError, UnicodeError): return None

def save(path, value):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f: f.write(value + "\n")

def utc(t): return datetime.fromtimestamp(t, timezone.utc).strftime("%H:%M:%S")
def rig(*a):
    r = subprocess.run(RIG + list(a), capture_output=True, text=True)
    return r.stdout.strip()

def wait_until(t):
    d = t - time.time()
    if d > 0: time.sleep(d)

def listen(slot, freq):
    """Record one slot starting at its boundary; return decoded [(snr, hz, tokens)]."""
    wait_until(slot)
    with tempfile.TemporaryDirectory() as d:
        w = os.path.join(d, "s.wav")
        r = subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "alsa", "-ar", "48000",
                            "-ac", "2", "-i", DEV, "-t", "13.7", "-ac", "1", "-ar", "12000",
                            "-fflags", "+bitexact", "-flags:a", "+bitexact", "-map_metadata", "-1", w])
        if r.returncode: print("  listen failed", file=sys.stderr); return []
        out = subprocess.run([DEC, w], capture_output=True, text=True).stdout
    msgs = []
    stamp = datetime.fromtimestamp(slot, timezone.utc).strftime("%Y-%m-%d %H:%M:%S")
    with open(LOG, "a") as lg:
        for line in out.splitlines():
            p = line.split()
            if len(p) >= 6 and re.fullmatch(r"\d{6}", p[0]) and p[4] == "~":
                snr, dt, hz, toks = float(p[1]), p[2], p[3], p[5:]
                msgs.append((snr, hz, toks))
                lg.write(f"{stamp} UTC  {freq} Hz  SNR {p[1]}  dt {dt}  +{hz} Hz  {' '.join(toks)}\n")
    return msgs

def transmit(slot, text, audio, vol):
    with tempfile.TemporaryDirectory() as d:
        w = os.path.join(d, "m.wav")
        subprocess.run([GEN, text, w, str(audio)], capture_output=True, check=True)
        print(f"{utc(slot)} UTC  TX: {text}")
        env = dict(os.environ, FT8_SLOT=str(slot), FT8_FAST="1")
        r = subprocess.run([TX, w, str(vol)], env=env, capture_output=True, text=True)
        out = r.stdout + r.stderr
        for l in out.splitlines():
            if re.search(r"ABORT|UNKEY|Could not|running|Radio is not", l): print("  " + l)
        return r.returncode == 0 and "ABORT" not in out

def rep(snr):  # FT8 signal report: sign + two digits
    v = max(-30, min(32, int(round(snr))))
    return f"{'-' if v < 0 else '+'}{abs(v):02d}"

def main():
    global CALL, GRID
    ap = argparse.ArgumentParser(add_help=False)
    ap.add_argument("-f"); ap.add_argument("-a", type=int, default=800)
    ap.add_argument("-v", type=float, default=0.9)
    ap.add_argument("-r", type=int, default=3)
    ap.add_argument("-c", metavar="CALL")
    ap.add_argument("--set-call", metavar="MYCALL"); ap.add_argument("--set-grid", metavar="MYGRID")
    ap.add_argument("-d", action="store_true"); ap.add_argument("--no-reply", action="store_true")
    ap.add_argument("-h", "--help", action="store_true")
    a = ap.parse_args()
    if a.help: print(__doc__); return
    if a.set_call is not None or a.set_grid is not None:
        new = []    # check everything before saving anything
        for label, value, parse, path in (("callsign", a.set_call, parse_call, CALL_FILE),
                                          ("grid", a.set_grid, parse_grid, GRID_FILE)):
            if value is None: continue
            if not parse(value): sys.exit(f"Not a valid {label}: {value}")
            new.append((label, parse(value), path))
        for label, value, path in new:
            save(path, value)
            print(f"Saved {label} {value} to {path}")
        return
    call, grid = load(CALL_FILE, parse_call), load(GRID_FILE, parse_grid)
    missing = ([] if call else ["--set-call YOURCALL"]) + ([] if grid else ["--set-grid YOURGRID"])
    if missing and not a.d:
        sys.exit("Settings missing. Set them with: ft8cq " + " ".join(missing))
    CALL, GRID = call or NO_CALL, grid or NO_GRID
    if subprocess.run(["pgrep", "-x", "qsstv"], capture_output=True).returncode == 0:
        sys.exit("QSSTV is running, close it first.")
    if subprocess.run(["pgrep", "-f", r"bin/ft8l[i]ve|ft8l[i]ve\.sh"], capture_output=True).returncode == 0:
        sys.exit("ft8live is running, stop it first.")
    if a.f: rig("F", a.f)
    freq = rig("f")
    ntx = 0
    max_tx = a.r + 6

    def tx(s, text):
        nonlocal ntx
        if a.d: print(f"{utc(s)} UTC  (dry run) would TX: {text}"); return True
        if ntx >= max_tx: print("Transmit limit reached."); return False
        ntx += 1
        return transmit(s, text, a.a, a.v)

    def next_slot(minimum=6):
        now = time.time(); sl = (int(now) // 15 + 1) * 15
        return sl + 15 if sl - now < minimum else sl

    partner = None; last = ""; psnr = 0.0; nxt = 0
    print(f"{CALL} {GRID} on {freq} Hz (+{a.a} Hz). Ctrl-C to stop.")
    try:
        if a.c:
            # ---- answer someone's CQ: find their slot, then call them in the opposite slot
            target = a.c.upper()
            print(f"Waiting for a CQ from {target} (up to 8 slots)...")
            sl = next_slot(0.5)
            for _ in range(8):
                heard = [t for _s, _h, t in listen(sl, freq) if t[0] == "CQ" and target in t[1:3]]
                if heard:
                    print(f"{utc(sl)} UTC  heard: {' '.join(heard[0])}")
                    partner, nxt = target, sl + 15
                    break
                sl += 15
            if not partner: print(f"Did not hear a CQ from {target}."); return
            if not tx(nxt, f"{partner} {CALL} {GRID}"): return
            got = False
            for rxs in (nxt + 15, nxt + 45):
                for snr, _hz, t in listen(rxs, freq):
                    if len(t) >= 3 and t[0] == CALL and t[1] == partner:
                        psnr, last, got = snr, t[2], True
                        print(f"{utc(rxs)} UTC  {partner}: {' '.join(t)}")
                if got: break
                if rxs == nxt + 15 and not a.d:   # call once more in the next free slot
                    if not tx(nxt + 30, f"{partner} {CALL} {GRID}"): break
            if not got: print(f"{partner} did not answer."); return
            nxt = rxs + 15
        else:
            # ---- call CQ up to -r times; one listen slot after each
            slot = next_slot()
            for rnd in range(a.r):
                if not tx(slot, f"CQ {CALL} {GRID}"): return
                rx = slot + 15
                for snr, _hz, t in listen(rx, freq):
                    if t[0] == CALL and len(t) >= 2:
                        print(f"{utc(rx)} UTC  >>> REPLY from {t[1]} ({' '.join(t)}) SNR {snr:+.0f}")
                        partner, last, psnr = t[1], (t[2] if len(t) > 2 else ""), snr
                        break
                if partner: break
                print(f"{utc(rx)} UTC  no answer (CQ {rnd+1}/{a.r})")
                slot += 30
            if not partner: print("No answers."); return
            if a.no_reply: print("(--no-reply) not answering."); return
            nxt = rx + 15

        # ---- QSO state machine; we transmit in the slot 'nxt', listen in nxt+15
        tries = 0
        while True:
            if last.startswith("R") and re.fullmatch(r"R[+-]\d{2}", last):
                out, done = f"{partner} {CALL} RR73", True
            elif last in ("RR73", "RRR", "73"):
                out, done = f"{partner} {CALL} 73", True
            elif re.fullmatch(r"[+-]\d{2}", last):
                out, done = f"{partner} {CALL} R{rep(psnr)}", False
            else:
                out, done = f"{partner} {CALL} {rep(psnr)}", False
            if not tx(nxt, out): break
            if done: print("QSO complete (log saved)."); break
            got = None
            for snr, _hz, t in listen(nxt + 15, freq):
                if len(t) >= 3 and t[0] == CALL and t[1] == partner:
                    got = (snr, t[2]); print(f"{utc(nxt+15)} UTC  {partner}: {' '.join(t)}")
            if got:
                psnr, last = got; tries = 0
            else:
                tries += 1; print(f"  no answer from {partner} ({tries}/3)")
                if tries >= 3: print("Giving up."); break
            nxt += 30
    except KeyboardInterrupt:
        print("\nStopped.")
    finally:
        if not a.d: rig("T", "0")
        print("Radio state:", "TX" if rig("t") == "1" else "receive")

if __name__ == "__main__":
    main()
