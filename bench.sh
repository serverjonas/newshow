#!/usr/bin/env bash
# Benchmark-Suite für show (Auftrag §29/§30/§31).
#
# Erzeugt Testvideos in verschiedenen Auflösungen/FPS und misst den Player
# bei verschiedenen Terminalgrößen. Ausgabe: eine Tabelle auf stdout.
#
# Verwendung:
#   ./bench.sh                 # Standard-Suite
#   ./bench.sh --unthrottled    # Render-Durchsatz ohne Master Clock
#   VIDEOS_DIR=/pfad ./bench.sh # eigene Videos verwenden

set -uo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
BIN="$HERE/target/release/show"
VIDEO_DIR="${VIDEOS_DIR:-/tmp/show-bench}"

UNTHROTTLED=0
for a in "$@"; do
  case "$a" in
    --unthrottled) UNTHROTTLED=1 ;;
    *) echo "unbekanntes Argument: $a" >&2; exit 2 ;;
  esac
done

if [ ! -x "$BIN" ]; then
  echo "bause show zuerst: cargo build --release" >&2
  exit 1
fi

mkdir -p "$VIDEO_DIR"

make_video() { # name res fps
  local name="$1" res="$2" fr="$3"
  local out="$VIDEO_DIR/${name}.mp4"
  if [ ! -f "$out" ]; then
    if ffmpeg -hide_banner -loglevel error -y -f lavfi -i "testsrc2=size=$res:rate=$fr" -t 8 \
        -c:v libx264 -preset veryfast -pix_fmt yuv420p "$out" 2>/dev/null; then
      : # ok
    else
      ffmpeg -hide_banner -loglevel error -y -f lavfi -i "testsrc2=size=$res:rate=$fr" -t 8 \
        -c:v mpeg4 -q:v 3 "$out"
    fi
  fi
}

declare -a VIDEOS=()
if [ -z "${VIDEOS_DIR:-}" ]; then
  make_video "640x360@24" 640x360 24
  make_video "1280x720@30" 1280x720 30
  make_video "1920x1080@30" 1920x1080 30
  make_video "1920x1080@60" 1920x1080 60
  VIDEOS=(
    "$VIDEO_DIR/640x360@24.mp4"
    "$VIDEO_DIR/1280x720@30.mp4"
    "$VIDEO_DIR/1920x1080@30.mp4"
    "$VIDEO_DIR/1920x1080@60.mp4"
  )
else
  for f in "$VIDEO_DIR"/*.mp4; do [ -f "$f" ] && VIDEOS+=("$f"); done
fi

SIZES=("80x24" "120x40" "160x50" "240x80" "320x100")
WORKERS="${WORKERS:-}"

run_one() { # video WxH → letzte Zeilen des Endberichts
  local video="$1" size="$2"
  local w="${size%x*}" h="${size#*x}"
  local extra=()
  [ -n "$WORKERS" ] && extra+=(--workers "$WORKERS")
  [ "$UNTHROTTLED" = 1 ] && extra+=(--unthrottled)
  local err
  # stderr (Endbericht) einfangen, stdout (Video-Ausgabe) verwerfen
  err="$("$BIN" --benchmark --width "$w" --height "$h" "${extra[@]}" "$video" 2>&1 >/dev/null)"
  local line
  line="$(printf '%s\n' "$err" | grep -E 'effektiv|Frames:|Output:|Timing:' | tr '\n' '|')"
  printf '%-8s %-16s %s\n' "$(basename "$video")" "$size" "$line"
}

printf '=== show Benchmark %s ===\n' "$(date '+%Y-%m-%d %H:%M')"
[ "$UNTHROTTLED" = 1 ] && printf '(Modus: --unthrottled — ohne Master Clock)\n'
printf '%-8s %-16s %s\n' "VIDEO" "TERMINAL" "KENNZAHLEN"
printf '%s\n' '----------------------------------------------------------------------'

for v in "${VIDEOS[@]}"; do
  for s in "${SIZES[@]}"; do
    run_one "$v" "$s"
  done
done

echo
echo "Tipp: einzelne Läufe mit --workers N / --renderer pixel / --color 256 wiederholen."
