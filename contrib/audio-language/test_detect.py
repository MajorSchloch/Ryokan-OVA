"""Run with python3 -B -m unittest discover -s contrib/audio-language."""

import contextlib
import io
import os
import subprocess
import sys
import unittest
from unittest.mock import Mock, patch

import detect


def packets(times):
    return [dict(codec_type="subtitle", stream_index=2, pts_time=t) for t in times]


def voiced(_start):
    return [], 8


class Sampling(unittest.TestCase):
    @patch.object(detect, "detect")
    def test_exit_codes_distinguish_technical_failure_and_uncertainty(self, probe):
        args = ["/models", "/retained", "1", "2", "480"]
        for error, code in [
            (TimeoutError(), 75),
            (subprocess.TimeoutExpired("ffprobe", 15), 75),
            (detect.MediaReadError("media path"), 74),
            (RuntimeError("detector error"), 74),
            (FileNotFoundError("private path"), 78),
            (ValueError("inconclusive speech"), 65),
            (KeyError("invalid data"), 1),
        ]:
            probe.side_effect = error
            with self.subTest(error=error), contextlib.redirect_stdout(io.StringIO()) as out:
                self.assertEqual(detect.main(args), code)
                self.assertEqual(out.getvalue(), "")

    @patch.object(detect, "detect", side_effect=TimeoutError)
    def test_retry_uses_the_same_file_and_streams(self, probe):
        args = ["/models", "/retained", "1", "2", "480"]
        for flag in ["0", "1"]:
            with patch.dict(os.environ, RYOKAN_AUDIO_RETRY=flag):
                self.assertEqual(detect.main(args), 75)
            probe.assert_called_with(detect.Path("/models"), detect.Path("/retained"),
                                     1, 2, 480.0, retry=flag == "1")

    def test_selects_independent_dense_dialogue_windows(self):
        cues = list(range(0, 360, 6))
        for start in [32, 152, 272]:
            cues.extend(range(start, start + 18))
        selected = detect.windows(packets(reversed(cues)), 2, 360, voiced)
        self.assertEqual([start for start, _, _ in selected], [32, 152, 272])

    def test_only_insufficient_speech_allows_another_distinct_window(self):
        cues = packets(range(0, 600, 3))
        read = Mock(side_effect=[None, None, ([], 4)] * 3)
        selected = detect.windows(cues, 2, 600, read)
        self.assertEqual([start for start, _, _ in selected], [66, 252, 438])
        self.assertEqual([call.args[0] for call in read.call_args_list],
                         [30, 48, 66, 216, 234, 252, 402, 420, 438])

        silent = Mock(return_value=None)
        with self.assertRaises(ValueError):
            detect.windows(cues, 2, 600, silent)
        self.assertEqual(silent.call_count, 3)

        broken = Mock(side_effect=TimeoutError)
        with self.assertRaises(TimeoutError):
            detect.windows(cues, 2, 600, broken)
        broken.assert_called_once()

    def test_stops_at_first_sufficient_window_in_each_third(self):
        read = Mock(side_effect=voiced)
        detect.windows(packets(range(0, 600, 3)), 2, 600, read)
        self.assertEqual([call.args[0] for call in read.call_args_list], [30, 216, 402])

    def test_sparse_credits_duplicate_or_invalid_cues_cannot_qualify(self):
        for times in [
            range(24), range(0, 360, 12), [2, 101, 320] * 30,
            [*range(0, 360, 3), float("nan")], [*range(0, 360, 3), 365],
        ]:
            with self.subTest(times=times), self.assertRaises(ValueError):
                detect.windows(packets(times), 2, 360, voiced)

    def test_requires_the_requested_subtitle_stream(self):
        cues = packets(range(0, 360, 3))
        for field, value in [("stream_index", 3), ("codec_type", "audio")]:
            with self.subTest(field=field), self.assertRaises(ValueError):
                detect.windows([*cues, {**cues[-1], field: value}], 2, 360, voiced)

    def test_silence_gaps_never_count_towards_speech_seconds(self):
        audio = range(18 * detect.RATE)
        spans = [dict(start=0, end=32000), dict(start=160000, end=192000)]
        speech, seconds = detect.voice(audio, spans)
        self.assertEqual(speech, [audio[:32000], audio[160000:192000]])
        self.assertEqual(seconds, 4)
        self.assertIsNone(detect.voice(audio, []))
        self.assertIsNone(detect.voice(audio, spans[:1]))
        for invalid in [spans * 2, [dict(start=0, end=len(audio) + 1)]]:
            with self.subTest(invalid=invalid), self.assertRaises(ValueError):
                detect.voice(audio, invalid)

    @patch.object(detect, "capture")
    def test_short_decode_fails_and_only_exact_audio_index_is_requested(self, capture):
        capture.return_value = b""
        with self.assertRaises(ValueError):
            detect.decode("/video name.mkv", 3, 70)
        args = capture.call_args.args[0]
        self.assertEqual(args[args.index("-map") + 1], "0:3")
        self.assertEqual(args[args.index("-i") + 1], "/video name.mkv")
        self.assertEqual(args[args.index("-protocol_whitelist") + 1], "file,pipe")

    def test_subprocess_limits_and_failure(self):
        def capture(script, timeout=2):
            return detect.capture([sys.executable, "-I", "-B", "-c", script], 3, timeout)

        self.assertEqual(capture("print('ok')"), b"ok\n")
        with self.assertRaises(ValueError):
            capture("print('oops')")
        with self.assertRaises(ValueError):
            capture("exit(1)")
        with self.assertRaises(TimeoutError):
            capture("import time; time.sleep(5)", 0.1)


if __name__ == "__main__":
    unittest.main()
