#!/bin/sh
# Install the own-use recorder and the hourly retraining as systemd user units.
# Copies the scripts out of the checkout, so switching branches there does not
# change what runs. Usage: install_own_use.sh /path/to/python-with-torch
# Undo: systemctl --user disable --now freefall-own-use.service freefall-auto-train.timer
set -eu
TORCH_PY=${1:?python with torch and transformers, e.g. the checkout venv}
HERE=$(cd "$(dirname "$0")" && pwd)
SRC=$(cd "$HERE/../.." && pwd)/src/freefall
BIN="$HOME/.freefall/decider/bin"
UNITS="$HOME/.config/systemd/user"
mkdir -p "$BIN" "$UNITS"
cp "$SRC/own_use.py" "$BIN/own_use.py"
cp "$HERE/build_data.py" "$HERE/train.py" "$HERE/model.py" "$HERE/auto_train.py" "$BIN/"
[ -e "$HOME/.freefall/decider/current.pt" ] || ln -s "$HOME/.freefall/decider/run3/model.pt" "$HOME/.freefall/decider/current.pt"

cat > "$UNITS/freefall-own-use.service" <<UNIT
[Unit]
Description=Freefall: learn the next step from your own use (no typed text, local only)
After=graphical-session.target
PartOf=graphical-session.target

[Service]
ExecStart=/usr/bin/python3 $BIN/own_use.py run
Restart=on-failure
RestartSec=30
Nice=10

[Install]
WantedBy=graphical-session.target
UNIT

cat > "$UNITS/freefall-auto-train.service" <<UNIT
[Unit]
Description=Freefall: retrain the next-step guesser when enough own steps are new and the GPU is free

[Service]
Type=oneshot
ExecStart=$TORCH_PY $BIN/auto_train.py --python $TORCH_PY
Nice=15
IOSchedulingClass=idle
StandardOutput=append:$HOME/.freefall/decider/auto/auto_train.log
StandardError=append:$HOME/.freefall/decider/auto/auto_train.log
UNIT

cat > "$UNITS/freefall-auto-train.timer" <<UNIT
[Unit]
Description=Freefall: hourly check whether to retrain the next-step guesser

[Timer]
OnBootSec=15min
OnUnitActiveSec=1h
Persistent=false

[Install]
WantedBy=timers.target
UNIT

mkdir -p "$HOME/.freefall/decider/auto"
systemctl --user daemon-reload
systemctl --user enable --now freefall-own-use.service freefall-auto-train.timer
echo "installed: pause with a click on the tray icon or: python3 $BIN/own_use.py pause"
