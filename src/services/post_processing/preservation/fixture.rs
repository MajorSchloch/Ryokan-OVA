use std::{fs, path::Path, process::Command};

pub(in crate::services::post_processing) fn tools_available() -> bool {
    ["ffmpeg", "ffprobe"]
        .iter()
        .all(|tool| Command::new(tool).arg("-version").output().is_ok())
}

fn ffmpeg() -> Command {
    let mut ff = Command::new("ffmpeg");
    ff.args(["-nostdin", "-loglevel", "error", "-y"]);
    ff
}

pub(in crate::services::post_processing) fn original(work: &Path, path: &Path) {
    let english = work.join("english.srt");
    let german = work.join("german.srt");
    fs::write(&english, "1\n00:00:00,000 --> 00:00:00,700\nHello there.\n").unwrap();
    fs::write(&german, "1\n00:00:00,000 --> 00:00:00,700\nGuten Tag.\n").unwrap();
    let font = work.join("fixture.ttf");
    // Minimal sfnt header and name table for a self-contained attachment.
    fs::write(
        &font,
        [
            0, 1, 0, 0, 0, 1, 0, 16, 0, 0, 0, 0, 110, 97, 109, 101, 0, 0, 0, 6, 0, 0, 0, 28, 0, 0,
            0, 6, 0, 0, 0, 0, 0, 6,
        ],
    )
    .unwrap();
    assert!(
        ffmpeg()
            .args([
                "-f",
                "lavfi",
                "-i",
                "color=size=1920x1080:rate=5:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=1",
                "-i"
            ])
            .arg(&english)
            .arg("-i")
            .arg(&german)
            .args([
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-map",
                "2:s",
                "-map",
                "3:s",
                "-c:v",
                "libx264",
                "-bf",
                "0",
                "-c:a",
                "pcm_s16le",
                "-c:s",
                "srt",
                "-metadata:s:a:0",
                "language=jpn",
                "-metadata:s:s:0",
                "language=eng",
                "-metadata:s:s:1",
                "language=deu",
                "-attach"
            ])
            .arg(&font)
            .args(["-metadata:s:t:0", "mimetype=application/x-truetype-font"])
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
}

pub(in crate::services::post_processing) fn transcode(
    source: &Path,
    output: &Path,
    keep_german: bool,
) {
    let mut ff = ffmpeg();
    ff.arg("-i").arg(source).args(["-map", "0"]);
    if !keep_german {
        ff.args(["-map", "-0:s:1"]);
    }
    assert!(
        ff.args([
            "-c",
            "copy",
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-crf",
            "28",
            "-metadata:s:t:0",
            "mimetype=font/ttf"
        ])
        .arg(output)
        .status()
        .unwrap()
        .success()
    );
}
