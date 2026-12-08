#!/bin/sh
# The pane bootstrap enters the agent cgroup before replacing itself with this shell.
set -eu
state=$1
python=$2
# Acknowledge shutdown requests but stay alive while the detached worker holds work.
trap 'printf "%s\n" requested > "$state/graceful"' USR1
trap 'printf "%s\n" requested > "$state/term"' TERM

sleep 90 &
"$python" -B - "$state" <<'PYTHON' &
import os
from pathlib import Path
import signal
import sys
import time

state = Path(sys.argv[1])
signal.signal(signal.SIGTERM, signal.SIG_IGN)
if os.fork() == 0:
    os.setsid()
    if os.fork() != 0:
        os._exit(0)
    ready = state / "detached.tmp"
    ready.write_text(str(os.getpid()))
    ready.replace(state / "detached")
    time.sleep(90)
    os._exit(0)
os.wait()
time.sleep(90)
PYTHON
tree=$!
while kill -0 "$tree" 2>/dev/null; do
    wait "$tree" || :
done
