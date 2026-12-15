#!/usr/bin/env bash
# Builds and flashes oxymesh with the board's partition table.
# Usage: scripts/flash.sh <board> <port>, board: m5, heltec-v4 (companions), m5-repeater,
# heltec-v4-repeater, m2-repeater, m5-room, heltec-v4-room, m2-room (servers)
# FEATURES=debug-log builds with those cargo features (debug-log: logs on the serial port, which
# the companion protocol then cannot use).
set -euo pipefail
cd "$(dirname "$0")/../firmware/esp32s3"
board="${1:?board: m5, heltec-v4, m5-repeater, heltec-v4-repeater, m2-repeater, m5-room, heltec-v4-room or m2-room}"
port="${2:?serial port (ls /dev/cu.*)}"
case "$board" in
  m5) bin=mc-m5; table=partitions.csv; size=4mb ;;
  heltec-v4) bin=mc-heltec-v4; table=partitions-heltec-v4.csv; size=16mb ;;
  m5-repeater) bin=rpt-m5; table=partitions.csv; size=4mb ;;
  heltec-v4-repeater) bin=rpt-heltec-v4; table=partitions-heltec-v4.csv; size=16mb ;;
  m2-repeater) bin=rpt-m2; table=partitions.csv; size=4mb ;;
  m5-room) bin=room-m5; table=partitions.csv; size=4mb ;;
  heltec-v4-room) bin=room-heltec-v4; table=partitions-heltec-v4.csv; size=16mb ;;
  m2-room) bin=room-m2; table=partitions.csv; size=4mb ;;
  *) echo "unknown board: $board" >&2; exit 1 ;;
esac
[ -f "$HOME/export-esp.sh" ] && . "$HOME/export-esp.sh"
cargo build --release --bin "$bin" ${FEATURES:+--features "$FEATURES"}
espflash flash --chip esp32s3 --port "$port" --flash-size "$size" --partition-table "$table" \
  "target/xtensa-esp32s3-none-elf/release/$bin"
