#!/usr/bin/env python3
"""Speech fixtures for the tests: 16 kHz mono 16-bit WAV plus the reference transcript (.txt).

  scripts/fixtures.py [out_dir]    # default: target/fixtures

Texts live in scripts/fixtures/*.txt; blank lines between paragraphs become 2.5 s pauses. Lengths
follow real dictations (median ~4 s, p99 ~27 s): nothing is longer than ~30 s. Needs the macOS
`say` voices Milena (ru), Samantha, Daniel and Karen (en), and ffmpeg.

A call taking turns (scripts/fixtures/call.txt, a `side: text` line per turn), "me" in one voice
and "them" in two by turns, is one WAV per side of the same length, `call-me.wav` and
`call-them.wav`, each side's text in `call-<side>.txt` and the turns' times and voices in
`call.json`.
"""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
import wave
from pathlib import Path

SRC = Path(__file__).parent / "fixtures"
VOICES = {"ru-short": "Milena", "ru-typical": "Milena", "ru-long": "Milena",
          "en-short": "Samantha", "en-paragraph": "Daniel"}
CALL_VOICES = {"me": ["Samantha"], "them": ["Daniel", "Karen"]}
# Silence before the first turn and after each one, in bytes of 16 kHz 16-bit audio.
CALL_GAP = 32_000


def ff(*args: str | Path) -> None:
    cmd = ["ffmpeg", "-nostdin", "-loglevel", "error", "-y", *map(str, args)]
    subprocess.run(cmd, check=True)


def call(tmp: Path, out: Path) -> None:
    turns = []
    for i, line in enumerate((SRC / "call.txt").read_text().splitlines()):
        side, text = line.split(": ", 1)
        voices = CALL_VOICES[side]
        voice = voices[sum(t[0] == side for t in turns) % len(voices)]
        aiff, raw = tmp / f"call-{i}.aiff", tmp / f"call-{i}.raw"
        subprocess.run(["say", "-v", voice, "-o", aiff, text], check=True)
        ff("-i", aiff, "-ar", "16000", "-ac", "1", "-f", "s16le", raw)
        turns.append((side, voice, text, raw.read_bytes()))

    total = CALL_GAP + sum(len(pcm) + CALL_GAP for *_, pcm in turns)
    tracks = {side: bytearray(total) for side in CALL_VOICES}
    at, listed = CALL_GAP, []
    for side, voice, text, pcm in turns:
        tracks[side][at:at + len(pcm)] = pcm
        listed.append({"side": side, "voice": voice, "start_ms": at // 32,
                       "end_ms": (at + len(pcm)) // 32, "text": text})
        at += len(pcm) + CALL_GAP

    for side, pcm in tracks.items():
        with wave.open(str(out / f"call-{side}.wav"), "wb") as w:
            w.setnchannels(1)
            w.setsampwidth(2)
            w.setframerate(16000)
            w.writeframes(bytes(pcm))
        said = [t["text"] for t in listed if t["side"] == side]
        (out / f"call-{side}.txt").write_text(" ".join(said) + "\n")

    (out / "call.json").write_text(json.dumps(listed, indent=2) + "\n")


def main() -> int:
    out = Path(sys.argv[1] if len(sys.argv) > 1 else "target/fixtures")
    out.mkdir(parents=True, exist_ok=True)
    for tool in ("say", "ffmpeg", "ffprobe"):
        if not shutil.which(tool):
            sys.exit(f"fixtures: {tool} not found")

    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        for name, voice in VOICES.items():
            text = (SRC / f"{name}.txt").read_text()
            paragraphs = [p.strip() for p in text.split("\n\n") if p.strip()]
            (tmp / f"{name}.say").write_text(" [[slnc 2500]] ".join(paragraphs))
            aiff = tmp / f"{name}.aiff"
            subprocess.run(["say", "-v", voice, "-o", aiff, "-f", tmp / f"{name}.say"], check=True)
            ff("-i", aiff, "-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le", out / f"{name}.wav")
            shutil.copy(SRC / f"{name}.txt", out / f"{name}.txt")

        # The en phrase again as 44.1 kHz stereo float: WAV decoding, downmix and resampling.
        ff("-i", tmp / "en-short.aiff", "-ar", "44100", "-ac", "2", "-c:a", "pcm_f32le",
           out / "en-short-44k.wav")
        shutil.copy(SRC / "en-short.txt", out / "en-short-44k.txt")
        call(tmp, out)

    # No speech: digital silence and quiet pink noise, 5 s each.
    ff("-f", "lavfi", "-i", "anullsrc=r=16000:cl=mono", "-t", "5", "-c:a", "pcm_s16le",
       out / "silence.wav")
    ff("-f", "lavfi", "-i", "anoisesrc=d=5:c=pink:r=16000:a=0.05", "-ac", "1", "-c:a",
       "pcm_s16le", out / "noise.wav")

    for wav in sorted(out.glob("*.wav")):
        secs = subprocess.run(
            ["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of",
             "default=nw=1:nk=1", wav], capture_output=True, text=True, check=True,
        ).stdout.strip()
        print(f"{wav.name:<28} {float(secs):6.1f} s")

    return 0


if __name__ == "__main__":
    sys.exit(main())
