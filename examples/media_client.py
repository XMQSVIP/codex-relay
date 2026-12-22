"""Send a local recording or video to the relay. Videos require av and Pillow."""
import argparse
import base64
import io
import json
import os
from pathlib import Path
import urllib.error
import urllib.request
import wave

AUDIO_TYPES = {".mp3": "mpeg", ".wav": "wav", ".m4a": "mp4", ".ogg": "ogg",
               ".opus": "ogg", ".flac": "flac", ".aac": "aac"}


def audio_part(mime, data):
    return {"type": "input_audio",
            "audio_url": f"data:audio/{mime};base64," + base64.b64encode(data).decode()}


def media_parts(path, frames=12):
    suffix = path.suffix.lower()
    if suffix in AUDIO_TYPES:
        return [audio_part(AUDIO_TYPES[suffix], path.read_bytes())]
    if suffix not in (".mp4", ".mov", ".m4v", ".webm", ".mkv", ".avi"):
        raise ValueError("无法识别媒体文件类型。")
    try:
        import av
    except ImportError:
        raise SystemExit("视频和 WebM 文件需要安装依赖，请运行 python3 -m pip install av Pillow。")

    parts = []
    # Decode only on the caller's machine. The relay never opens the source path.
    with path.open("rb") as source, av.open(source, options={"protocol_whitelist": "pipe"}) as container:
        video = next(iter(container.streams.video), None)
        audio = next(iter(container.streams.audio), None)
        if video is None and audio is None:
            raise ValueError("文件中没有可读取的画面或音轨。")
        if video is not None:
            duration = (float(video.duration * video.time_base) if video.duration
                        else (container.duration or 0) / av.time_base)
            if duration <= 0:
                raise ValueError("无法确定视频时长，请先导出包含时长的文件。")
            step = duration / frames
            next_time = 0
            start = float((video.start_time or 0) * video.time_base)
        sound = io.BytesIO()
        with wave.open(sound, "wb") as wav:
            wav.setparams((1, 2, 16000, 0, "NONE", "NONE"))
            resampler = av.AudioResampler(format="s16", layout="mono", rate=16000)

            def write_sound(frame):
                for chunk in resampler.resample(frame):
                    wav.writeframesraw(bytes(chunk.planes[0])[:chunk.samples * 2])

            streams = [s for s in (video, audio) if s is not None]
            for frame in container.decode(*streams):
                if isinstance(frame, av.AudioFrame):
                    write_sound(frame)
                elif frame.time is not None and frame.time - start >= next_time and next_time < duration:
                    timestamp = frame.time - start
                    image = frame.to_image()
                    image.thumbnail((1024, 1024))
                    jpeg = io.BytesIO()
                    image.save(jpeg, "JPEG", quality=85)
                    parts.extend([{"type": "input_text", "text": f"视频画面 {timestamp:.3f} 秒"},
                                  {"type": "input_image", "image_url": "data:image/jpeg;base64," +
                                   base64.b64encode(jpeg.getvalue()).decode()}])
                    next_time = (int(timestamp / step) + 1) * step
            if audio is not None:
                write_sound(None)
                if not wav.getnframes():
                    raise ValueError("音轨为空。")
        if video is not None and not parts:
            raise ValueError("视频没有可读取的带时间戳画面。")
        if audio is not None:
            parts.append(audio_part("wav", sound.getvalue()))
    return parts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("file", type=Path)
    parser.add_argument("prompt", nargs="?", default="请根据附件总结内容，并标出重要时间点。")
    args = parser.parse_args()
    base = os.environ.get("BRIDGE_BASE_URL", "http://127.0.0.1:4317/v1")
    key = os.environ["BRIDGE_API_KEY"]
    content = [{"type": "input_text", "text": args.prompt}, *media_parts(args.file)]
    body = {"model": os.environ.get("BRIDGE_MODEL", "gpt-6.3-astra"), "store": False,
            "input": [{"role": "user", "content": content}]}
    request = urllib.request.Request(base.rstrip("/") + "/responses", data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json", "Authorization": "Bearer " + key})
    try:
        with urllib.request.urlopen(request, timeout=300) as response:
            result = json.load(response)
    except urllib.error.HTTPError as error:
        raise SystemExit(f"HTTP {error.code} {error.read(2048).decode(errors='replace')}")
    if result.get("error"):
        raise SystemExit(result["error"])
    for item in result["output"]:
        if item["type"] == "message":
            for part in item["content"]:
                if part["type"] == "output_text":
                    print(part["text"])


if __name__ == "__main__":
    main()
