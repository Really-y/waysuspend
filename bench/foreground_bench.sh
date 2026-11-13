#!/bin/bash
# $1 = "with" | "without"
export XDG_RUNTIME_DIR=$(mktemp -d) WAYSUSPEND_STATE_DIR=$(mktemp -d); chmod 700 $XDG_RUNTIME_DIR
unset DISPLAY WAYLAND_DISPLAY SWAYSOCK
WLR_BACKENDS=headless WLR_LIBINPUT_NO_DEVICES=1 WLR_RENDERER=pixman sway -c /tmp/claude-0/demo-sway.cfg >/dev/null 2>&1 & S=$!
for i in $(seq 50); do ls $XDG_RUNTIME_DIR/sway-ipc.* >/dev/null 2>&1 && break; sleep 0.1; done
export SWAYSOCK=$(ls $XDG_RUNTIME_DIR/sway-ipc.*) WAYLAND_DISPLAY=wayland-1; sleep 0.5
V=/home/user/waysuspend/target/release/examples/wl_victim
printf '[Default]\nsuspend_delay = 1\nresume_every = 0\nonly_on_battery = false\n[Background]\nmatch_app_id_contains = bgapp\n' > $XDG_RUNTIME_DIR/c.conf
PIDS=""
for i in $(seq 8); do $V --app-id bgapp --title "BG$i" --busy & PIDS="$PIDS $!"; sleep 0.15; done
[ "$1" = with ] && { /home/user/waysuspend/target/release/waysuspend -c $XDG_RUNTIME_DIR/c.conf >/dev/null 2>&1 & D=$!; }
sleep 0.5
$V --app-id foreground --title "Sizin tetbiq" --busy --counter $XDG_RUNTIME_DIR/fg.cnt & F=$!; PIDS="$PIDS $F"
sleep 2.5   # warm-up; background apps get suspended after 1s
cnt(){ od -An -tu8 $XDG_RUNTIME_DIR/fg.cnt | tr -d ' '; }
cpu(){ awk '{print $14+$15}' /proc/$F/stat; }
a=$(cnt); c0=$(cpu); sleep 10; b=$(cnt); c1=$(cpu)
stopped=$(for p in $PIDS; do ps -o stat= $p; done | grep -c '^T')
echo "$1: foreground_work=$((b-a)) foreground_cpu_s=$(echo "scale=2; ($c1-$c0)/100" | bc) background_stopped=$stopped/8"
[ -n "$D" ] && kill $D && wait $D 2>/dev/null
kill $PIDS $S 2>/dev/null; wait 2>/dev/null
