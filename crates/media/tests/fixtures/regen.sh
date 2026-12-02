#!/usr/bin/env bash
# Regenerate the tiny committed media fixture.
# The committed clip must stay <= 200 KB so the repository does not grow.
set -euo pipefail

HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="$HERE/sample.mp4"

nice -n 19 ffmpeg -y -hide_banner -loglevel error \
  -f lavfi -i "testsrc2=size=320x180:rate=30:duration=2" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000:duration=2" \
  -vf "format=yuv420p" \
  -c:v libx264 -threads 2 -preset slow -crf 30 -g 15 \
  -c:a aac -b:a 64k \
  "$OUT"

size=$(stat -c%s "$OUT" 2>/dev/null || stat -f%z "$OUT")
echo "wrote $OUT ($size bytes)"

(( size <= 200 * 1024 )) || { echo "fixture exceeds 200 KiB" >&2; exit 1; }

ALPHA_EXPR="color=c=black:s=64x32:r=10,format=rgba,geq=r='if(lt(X,32),240,0)':g='if(gte(X,32),min(255,40+N*60),0)':b='if(gte(X,32),220,0)':a='if(lt(X,32),255,if(lt(Y,16),128,0))'"

nice -n 19 ffmpeg -y -hide_banner -loglevel error \
  -f lavfi -i "$ALPHA_EXPR" \
  -frames:v 4 -c:v libvpx-vp9 -pix_fmt yuva420p -lossless 1 \
  "$HERE/alpha_vp9.webm"

nice -n 19 ffmpeg -y -hide_banner -loglevel error \
  -f lavfi -i "$ALPHA_EXPR" \
  -frames:v 4 -c:v prores_ks -profile:v 4444 -pix_fmt yuva444p10le \
  "$HERE/alpha_prores4444.mov"

for f in "$HERE/alpha_vp9.webm" "$HERE/alpha_prores4444.mov"; do
  fsize=$(stat -c%s "$f" 2>/dev/null || stat -f%z "$f")
  echo "wrote $f ($fsize bytes)"
  (( fsize <= 100 * 1024 )) || { echo "alpha fixture $f exceeds 100 KiB" >&2; exit 1; }
done
