#!/bin/bash
# Prove the built-in muxer path: run the app with ffmpeg hidden from PATH.
set -u
cd ~/work/movie || exit 1
rm -rf /tmp/lotus-native; mkdir -p /tmp/lotus-native
HAUL_DEMO_DELAY=0.1 python3 scripts/local-test-stream.py --serve > /tmp/stream2.log 2>&1 &
STREAM=$!
env -i HOME="$HOME" PATH=/tmp/emptybin ./target/release/lotus-downloader --no-open --dir /tmp/lotus-native --port 4781 > /tmp/lotus-native.log 2>&1 &
APP=$!
for i in $(seq 1 40); do curl -s -o /dev/null http://127.0.0.1:4781/api/state && break; sleep 0.2; done
u=$(sed -n '7p' /tmp/hls-urls.txt)
curl -s -X POST http://127.0.0.1:4781/api/jobs -H 'Content-Type: application/json' --data "{\"url\":\"$u\"}" > /dev/null
for i in $(seq 1 60); do
  st=$(curl -s http://127.0.0.1:4781/api/state | python3 -c 'import json,sys; print(json.load(sys.stdin)["jobs"][0]["status"])')
  [ "$st" = "done" ] && break
  [ "$st" = "error" ] && break
  sleep 1
done
curl -s http://127.0.0.1:4781/api/state | python3 -c 'import json,sys; j=json.load(sys.stdin)["jobs"][0]; print("status:", j["status"], "| note:", j["note"], "| output:", j["output"])'
echo "--- files ---"
ls -la /tmp/lotus-native/ | head
f=$(ls /tmp/lotus-native/*.mp4 2>/dev/null | head -1)
if [ -n "$f" ]; then
  ffprobe -v error -show_entries format=duration,size -show_entries stream=codec_name,width,height -of default=nw=1 "$f" 2>&1 | head -8
else
  echo "no mp4 produced"
fi
kill $STREAM $APP 2>/dev/null
