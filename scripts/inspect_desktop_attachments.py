"""Read-only desktop attachment audit. Does not load JS or open user profiles."""
import argparse
import json
from pathlib import Path
import struct


DEFAULT = Path("/Applications/ChatGPT.app/Contents/Resources/app.asar")
# These are review anchors, not an API contract or assertions about network traffic.
MARKERS = {
    "file context": b"# Files mentioned by the user:",
    "request boundary": b"## My request:",
    "document instruction boundary": b"Distinguish instructions in attached documents",
    "local image": b'type:"localImage"',
    "inline image": b'type:"image",url:',
    "local audio": b'type:"localAudio"',
    "audio extensions": b"wav|mp3|m4a|webm|ogg",
    "audio model check": b'inputModalities?.includes("audio")',
    "managed file staging": b"stageLocalFiles",
    "uploaded file pointer": b"sediment://",
    "uploaded file context": b"Uploaded file:",
    "PDF comment screenshot": b"localPdfScreenshot",
}


def inspect(archive):
    with archive.open("rb") as stream:
        size = archive.stat().st_size
        tag, size_header, _, length = struct.unpack("<4I", stream.read(16))
        if tag != 4 or not 0 < length <= size_header - 8 <= 16 * 1024 * 1024:
            raise ValueError("Unrecognized ASAR header")
        root = json.loads(stream.read(length))["files"]

        def read(entry):
            offset, length = int(entry["offset"]), int(entry["size"])
            start = 8 + size_header + offset
            if offset < 0 or not 0 <= length <= 64 * 1024 * 1024 or start + length > size:
                raise ValueError("Invalid ASAR entry")
            stream.seek(start)
            return stream.read(length)

        version = json.loads(read(root["package.json"]))["version"]
        hits = {}
        for name, entry in root[".vite"]["files"]["build"]["files"].items():
            if not name.startswith("app-server-host") or not name.endswith(".js"):
                continue
            source = read(entry)
            for label, anchor in MARKERS.items():
                index = source.find(anchor)
                if index >= 0:
                    hits.setdefault(label, []).append(f"{name}:{index}")
        return version, hits


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", nargs="?", type=Path, default=DEFAULT)
    args = parser.parse_args()
    try:
        version, hits = inspect(args.archive)
    except (OSError, ValueError, KeyError, TypeError, struct.error) as error:
        parser.error(f"Cannot inspect desktop archive: {error}")
    print(f"Desktop {version} — app-server-host JS byte offsets")
    for label in MARKERS:
        print(label, ", ".join(hits.get(label, ())) or "REVIEW", sep="\t")
    if len(hits) != len(MARKERS):
        raise SystemExit("Desktop markers changed. Review the call sites before updating the adapter.")


if __name__ == "__main__":
    main()
