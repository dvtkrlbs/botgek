FROM python:3.13-alpine
# deno: yt-dlp'nin YouTube JS doğrulamasını çözmesi için; ffmpeg: video + sesi tek MP4'te birleştirir.
RUN apk add --no-cache ffmpeg deno
RUN pip install -q --root-user-action=ignore 'yt-dlp[default]'
COPY server.py /app/server.py
# yt-dlp her açılışta güncellenir (YouTube değiştikçe `docker compose restart` yeter); güncelleme
# başarısızsa kurulu sürümle açılır.
CMD ["sh", "-c", "pip install -q --root-user-action=ignore -U 'yt-dlp[default]'; exec python -u /app/server.py"]
