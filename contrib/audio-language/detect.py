"""Offline language evidence for one audio stream. Never transcribe or store media."""

import json
import math
import os
import selectors
import subprocess
import sys
import time
from bisect import bisect_left
from pathlib import Path

RATE = 16_000
WINDOW = 18
MIN_SPEECH = 4
INPUT = [
    "-v", "error", "-max_alloc", "67108864", "-protocol_whitelist", "file,pipe",
    "-f", "matroska",
]


class MediaReadError(ValueError):
    """The media subprocess failed before returning complete input."""


def capture(args, limit, timeout=15):
    """Bound even malformed media that produces excessive output or stalls."""
    deadline = time.monotonic() + timeout
    data = bytearray()
    with subprocess.Popen(
        args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL
    ) as child:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(child.stdout, selectors.EVENT_READ)
                while True:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0 or not selector.select(remaining):
                        raise TimeoutError
                    block = os.read(child.stdout.fileno(), 65536)
                    if not block:
                        break
                    data.extend(block)
                    if len(data) > limit:
                        raise ValueError("media output exceeded limit")
            if child.wait(timeout=deadline - time.monotonic()):
                raise MediaReadError("media check failed")
        finally:
            if child.poll() is None:
                child.kill()
    return data


def windows(packets, index, duration, read_voice):
    # Take one dense run of dialogue per third of the subtitle cues. Also
    # require coverage in physical time so clustered credits cannot qualify.
    times = set()
    for packet in packets:
        if packet["codec_type"] != "subtitle" or packet["stream_index"] != index:
            raise ValueError("unexpected stream")
        t = float(packet["pts_time"])
        if not 0 <= t <= duration:
            raise ValueError("invalid cue time")
        times.add(t)
    pts = sorted(times)
    if len(pts) < 24 or pts[-1] - pts[0] < duration / 2:
        raise ValueError("insufficient dialogue coverage")
    selected = []
    tried = []
    for i in range(3):
        begin = len(pts) * (5 + 31 * i) // 100
        end = len(pts) * (27 + 31 * i) // 100
        earliest = selected[-1][0] + max(WINDOW, duration / 8) if selected else 0
        if i == 2:
            earliest = max(earliest, selected[0][0] + duration / 2 - WINDOW)
        candidates = [
            (bisect_left(pts, pts[k] + WINDOW) - k, pts[k])
            for k in range(begin, end) if earliest <= pts[k] <= duration - WINDOW
        ]
        # A dense stretch can be song lyrics or signs. Only a shortage of
        # speech permits another decode. Never reuse any part of a sample.
        attempts = 0
        for count, start in sorted(candidates, key=lambda pair: -pair[0]):
            if count < 3 or attempts == 3:
                break
            if any(abs(start - prior) < WINDOW for prior in tried):
                continue
            tried.append(start)
            attempts += 1
            result = read_voice(start)
            if result is not None:
                selected.append((start, *result))
                break
        if len(selected) != i + 1:
            raise ValueError("insufficient separate dialogue windows")
    return selected


def decode(source, index, start, timeout=15):
    data = capture([
        "ffmpeg", "-nostdin", "-xerror", "-threads", "1", *INPUT,
        "-ss", str(start), "-i", source, "-map", f"0:{index}", "-vn", "-sn",
        "-dn", "-t", str(WINDOW), "-ar", str(RATE), "-ac", "1", "-f", "s16le", "pipe:1",
    ], WINDOW * RATE * 2, timeout)
    if len(data) < (WINDOW - 0.1) * RATE * 2:
        raise ValueError("short audio sample")
    return data


def voice(samples, spans):
    speech = []
    previous = 0
    for span in spans:
        start, end = span["start"], span["end"]
        if not previous <= start < end <= len(samples):
            raise ValueError("invalid speech interval")
        speech.append(samples[start:end])
        previous = end
    seconds = sum(map(len, speech)) / RATE
    if seconds > WINDOW:
        raise ValueError("invalid speech duration")
    if seconds < MIN_SPEECH:
        return None
    return speech, seconds


def detect(root, source, audio, subtitle, duration, retry=False):
    if (
        not root.is_absolute() or not (root / "model" / "tokenizer.json").is_file()
        or not (root / "linux" / "faster_whisper").is_dir()
        or not source.is_absolute() or not source.is_file()
    ):
        raise FileNotFoundError("missing detector or media")
    if (
        not 0 <= audio <= 65535 or not 0 <= subtitle <= 65535
        or audio == subtitle or not 3 * WINDOW <= duration <= 4 * 3600
    ):
        raise ValueError("invalid inputs")
    read_timeout = 30 if retry else 15
    deadline = time.monotonic() + 60
    probe = capture([
        "ffprobe", *INPUT, "-select_streams", str(subtitle), "-show_packets",
        "-show_entries", "packet=codec_type,stream_index,pts_time", "-of", "json", source,
    ], 2 * 1024 * 1024, read_timeout)
    os.environ.update(
        HF_HUB_OFFLINE="1", HF_HUB_DISABLE_TELEMETRY="1",
        OMP_NUM_THREADS="2", OPENBLAS_NUM_THREADS="1",
    )
    sys.path.insert(0, str(root / "linux"))
    import numpy as np
    import onnxruntime
    onnxruntime.disable_telemetry_events()
    from faster_whisper import WhisperModel
    from faster_whisper.vad import VadOptions, get_speech_timestamps

    vad = VadOptions(
        threshold=0.6, min_speech_duration_ms=250, min_silence_duration_ms=250,
        speech_pad_ms=0,
    )

    def read_voice(start):
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError
        pcm = decode(source, audio, start, min(read_timeout, remaining))
        samples = np.frombuffer(pcm, dtype="<i2").astype(np.float32) / 32768.0
        return voice(samples, get_speech_timestamps(samples, vad))

    # Freeze all three windows before any language is predicted.
    selected = windows(json.loads(probe)["packets"], subtitle, duration, read_voice)
    model = WhisperModel(
        str(root / "model"), device="cpu", cpu_threads=2, compute_type="int8",
        local_files_only=True,
    )
    evidence = []
    for start, speech, seconds in selected:
        language, score, _ = model.detect_language(audio=np.concatenate(speech))
        # Stop on the first inconclusive result. A later model failure must
        # never turn a known weak or conflicting prediction into a retry.
        if (not math.isfinite(score) or not 0.95 <= score <= 1
                or (evidence and evidence[0]["language"] != language)):
            raise ValueError("inconclusive speech")
        evidence.append(dict(start=start, speech=seconds, language=language, score=float(score)))
    return evidence


def main(argv):
    # Private exit protocol with audio_language.rs. Never send partial scores,
    # dialogue, paths or model exceptions to the caller.
    try:
        root, source, audio, subtitle, duration = argv
        result = detect(Path(root), Path(source), int(audio), int(subtitle), float(duration),
                        retry=os.environ.get("RYOKAN_AUDIO_RETRY") == "1")
        print(json.dumps(result, allow_nan=False, separators=(",", ":")))
        return 0
    except (TimeoutError, subprocess.TimeoutExpired):
        return 75
    except (FileNotFoundError, PermissionError, ImportError):
        return 78
    except (MediaReadError, OSError, MemoryError, RuntimeError):
        return 74
    except ValueError:
        return 65
    except Exception:
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
