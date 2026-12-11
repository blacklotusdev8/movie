#!/usr/bin/env python3
"""Dev fixture: build local HLS playlists over generated segments and serve
them slowly, so the UI has real in-flight downloads to show.

usage: python3 scripts/local-test-stream.py [--root /tmp/hls] [--port 8099]
"""
import argparse, http.server, os, socketserver, time, urllib.parse

NAMES = [
    ("a", "الخزنة-الهادئة"),
    ("b", "رحلة-الصحراء"),
    ("c", "مؤتمر-المدينة"),
    ("d", "حلقات-الظهر"),
    ("e", "أرشيف-الشتاء"),
    ("f", "تجربة-الشبكة"),
]
SHORT = ("s", "مقطع-قصير")

def write_playlist(root, slug, name, count):
    d = os.path.join(root, slug)
    os.makedirs(d, exist_ok=True)
    lines = ["#EXTM3U", "#EXT-X-VERSION:3", "#EXT-X-TARGETDURATION:2",
             "#EXT-X-MEDIA-SEQUENCE:0", "#EXT-X-PLAYLIST-TYPE:VOD"]
    for i in range(count):
        lines.append("#EXTINF:2.000,")
        lines.append(f"../segments/seg-{i:05d}.ts")
    lines.append("#EXT-X-ENDLIST")
    path = os.path.join(d, name + ".m3u8")
    with open(path, "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")
    return path

def build(root, port):
    segs = sorted(f for f in os.listdir(os.path.join(root, "segments")) if f.endswith(".ts"))
    total = len(segs)
    urls = []
    for slug, name in NAMES:
        write_playlist(root, slug, name, total)
        urls.append(f"http://127.0.0.1:{port}/{slug}/{urllib.parse.quote(name)}.m3u8")
    slug, name = SHORT
    write_playlist(root, slug, name, 6)
    urls.append(f"http://127.0.0.1:{port}/{slug}/{urllib.parse.quote(name)}.m3u8")
    with open("/tmp/hls-urls.txt", "w", encoding="utf-8") as f:
        f.write("\n".join(urls) + "\n")
    print("\n".join(urls))

class Slow(http.server.SimpleHTTPRequestHandler):
    def __init__(self, *a, **kw):
        super().__init__(*a, directory=kw.pop("directory", "/tmp/hls"), **kw)
    def do_GET(self):
        time.sleep(float(os.environ.get("HAUL_DEMO_DELAY", "0.42")))
        return super().do_GET()
    def log_message(self, *a):
        pass

if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("--root", default="/tmp/hls")
    ap.add_argument("--port", type=int, default=8099)
    ap.add_argument("--serve", action="store_true")
    args = ap.parse_args()
    build(args.root, args.port)
    if args.serve:
        socketserver.ThreadingTCPServer.allow_reuse_address = True
        with socketserver.ThreadingTCPServer(("127.0.0.1", args.port), Slow) as httpd:
            print("serving", args.root, "on", args.port, flush=True)
            httpd.serve_forever()
