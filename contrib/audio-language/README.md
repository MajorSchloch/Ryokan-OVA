# Offline audio language checks

Enable this optional check when a missing or incorrect audio tag prevents an episode from importing. Ryokan runs Whisper Base on the CPU during post-processing. It can also revisit one eligible episode per pass from a partially imported torrent pack. Keep the original job, its selection and the downloaded files in place so Ryokan can verify ownership and reuse the file.

## Set up on Linux x86-64

From the repository root, build the bundle in a fresh directory on the Docker host. Use the same Ryokan revision as your app. The build downloads pinned dependencies and model files and verifies their hashes.

```sh
docker buildx build --platform linux/amd64 \
  --output type=local,dest=/srv/ryokan-audio \
  contrib/audio-language
(cd /srv/ryokan-audio/model && sha256sum -c -) < contrib/audio-language/model.sha256
```

The bundle contains executable Python dependencies. Keep it outside downloads and media folders, readable by Ryokan and writable only by trusted administrators. Add these entries to the existing service, keeping its other settings and mounts.

```yaml
services:
  ryokan:
    environment:
      - RYOKAN_AUDIO_MODEL_DIR=/opt/ryokan-audio
    volumes:
      - /srv/ryokan-audio:/opt/ryokan-audio:ro
```

Run `docker compose up -d --no-deps ryokan` from your Compose directory. The Ryokan image includes Python, FFmpeg and ffprobe. The check runs inside the existing container. Remove the environment entry and mount and recreate the service to disable it.

## What qualifies

- Use **Copy** or **Hardlink** with media requirements enabled. A missing episode must have a Matroska file with one video stream, one dialogue track and a required, selectable embedded text subtitle. The audio tag must fail the configured minimum while the resolution, subtitles and other minimum checks pass.
- Ryokan fixes the sample positions before predicting languages. Three separated 18-second windows must each contain at least four seconds of speech and identify the same supported language with a model score of at least 0.95. Sampling can miss language changes elsewhere in the episode.
- A match produces a separate library copy with the corrected audio tag, even in Hardlink mode. Allow space for a full copy. Ryokan copies the streams without re-encoding, compares stream hashes and checks the new file against the current requirements. The original download stays unchanged.
- A clear mismatch allows normal recovery to try another source. Uncertain speech, conflicting results or a failed verification leave the file for review. Check the release's **Activity** for the outcome. Existing library files, upgrades, movies and multi-audio files are outside this check.

Ryokan retries a detector timeout or processing error once on the same file. The retry allows up to 30 seconds per media read instead of 15, within the same 100-second total budget. Low confidence or conflicting languages stop the check immediately.

Older versions recorded some technical failures as uncertain speech. Ryokan can recheck those exact retained pack holds once. Two complete checks must agree on the same speech samples and confirm the required language before import. The original hold stays in Activity.

Audio stays on the server. The detector processes samples in memory, produces no transcripts and saves no clips. Import records can include track identifiers, language labels, sample times and scores.
