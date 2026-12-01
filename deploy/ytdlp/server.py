"""cobalt API'sinin botgek'in kullandığı parçası, yt-dlp ile.

POST /  {"url": "...", "videoQuality": "1080"}  → videoyu indirir (h264 + aac, tek MP4) ve
         {"status": "tunnel", "url": "<API_URL>file/<ad>.mp4"} döner.
GET /file/<ad>.mp4                               → dosyayı bir kez verir, sonra siler.

Yalnızca YouTube kabul edilir; Pi'nin belleği için aynı anda tek indirme yapılır.
Yerel ağda çalışır, internete açılmamalıdır.
"""

import json
import os
import re
import secrets
import shutil
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

API_URL = os.environ["API_URL"].rstrip("/") + "/"
WORK = tempfile.mkdtemp(prefix="ytdlp-")
# İndirilen ama alınmayan dosyalar bu süreden sonra silinir (saniye).
FILE_TTL = 600
DOWNLOAD_TIMEOUT = 300
YOUTUBE = re.compile(
    r"^https://(?:www\.|m\.)?(?:youtube\.com/(?:watch\?v=|shorts/)|youtu\.be/)[A-Za-z0-9_-]{11}"
)
NAME = re.compile(r"^/file/([A-Za-z0-9_-]{22}\.mp4)$")
QUALITIES = {"144", "240", "360", "480", "720", "1080", "1440", "2160", "4320", "max"}
one_at_a_time = threading.Lock()


def download(url: str, quality: str) -> str:
    height = "" if quality == "max" else f"[height<={quality}]"
    name = secrets.token_urlsafe(16) + ".mp4"
    path = os.path.join(WORK, name)
    fmt = f"bv*{height}[vcodec^=avc1]+ba[ext=m4a]/b{height}[ext=mp4]"
    with one_at_a_time:
        subprocess.run(
            ["yt-dlp", "-q", "--no-warnings", "--no-playlist", "--no-part",
             "-f", fmt, "--merge-output-format", "mp4", "-o", path, "--", url],
            check=True, timeout=DOWNLOAD_TIMEOUT, stdout=subprocess.DEVNULL,
        )
    return name


def sweep() -> None:
    while True:
        time.sleep(60)
        for entry in os.scandir(WORK):
            if time.time() - entry.stat().st_mtime > FILE_TTL:
                os.remove(entry.path)


class Handler(BaseHTTPRequestHandler):
    def reply(self, status: int, body: dict) -> None:
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def error(self, code: str) -> None:
        self.reply(400, {"status": "error", "error": {"code": code}})

    def do_POST(self) -> None:
        try:
            length = int(self.headers.get("Content-Length", "0"))
            request = json.loads(self.rfile.read(max(0, min(length, 4096))) or b"{}")
            url = str(request.get("url", ""))
            quality = str(request.get("videoQuality", "1080"))
        except (ValueError, AttributeError):
            return self.error("error.api.invalid_body")
        if not YOUTUBE.match(url) or quality not in QUALITIES:
            return self.error("error.api.link.unsupported")
        try:
            name = download(url, quality)
        except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
            return self.error("error.api.fetch.fail")
        self.reply(200, {"status": "tunnel", "url": f"{API_URL}file/{name}"})

    def do_GET(self) -> None:
        match = NAME.match(self.path)
        path = match and os.path.join(WORK, match.group(1))
        if not path or not os.path.isfile(path):
            return self.reply(404, {"status": "error", "error": {"code": "error.api.not_found"}})
        try:
            with open(path, "rb") as file:
                self.send_response(200)
                self.send_header("Content-Type", "video/mp4")
                self.send_header("Content-Length", str(os.fstat(file.fileno()).st_size))
                self.end_headers()
                shutil.copyfileobj(file, self.wfile)
        finally:
            os.remove(path)

    def log_message(self, format: str, *args) -> None:
        pass


if __name__ == "__main__":
    threading.Thread(target=sweep, daemon=True).start()
    ThreadingHTTPServer(("0.0.0.0", 9000), Handler).serve_forever()
