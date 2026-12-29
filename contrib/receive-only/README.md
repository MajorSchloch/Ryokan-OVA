# Receive-only pack worker

This optional companion retrieves selected files from a public BitTorrent v1 pack. It requires an authenticated metainfo file and exact native file indices from Ryokan. The pinned librqbit build disables peer payload uploads for the entire session, including while a download is in progress. The worker ignores tracker and web-seed URLs in the metainfo and discovers peers through DHT. It has no HTTP service or incoming BitTorrent listener.

Build with `docker build -t ryokan-receive-only .`. Run the image in the **same VPN network namespace as the download client**, with no published ports. Mount only the private spool. Use the same numeric UID and GID as Ryokan, with a spool directory writable by that user.

```yaml
services:
  receive-only:
    image: ryokan-receive-only
    network_mode: service:gluetun
    user: "1000:1000"
    restart: unless-stopped
    read_only: true
    cap_drop: [ALL]
    security_opt: [no-new-privileges:true]
    volumes:
      - /srv/ryokan-receive:/spool
```

Mount the same private host directory in Ryokan. Substitute your own paths and user IDs. An existing VPN in a separate Compose project needs its actual container namespace. The worker needs no mounts from the media library or download client.

## Job lifecycle

Each job has a unique `jobs/<32 lowercase hexadecimal digits>` directory. Write `source.torrent` first. After ownership is committed, atomically publish `request.json` as the final step. Its `files` list contains zero-based native indices, full paths including the torrent root, and exact byte sizes.

```json
{"info_hash":"0123456789abcdef0123456789abcdef01234567","files":[{"index":1,"name":"Pack/E02.mkv","size":32768}]}
```

The worker binds the job to that selection on the first start. It rechecks existing private staging data on retry. Whole pieces at the edge of a selected file can contain bytes of an adjacent file. Only the selected files reach `output/`. After piece verification, the worker publishes `result.json` with the original file fields, each file’s SHA-256 in `sha256`, and `uploaded_bytes: 0`. Ryokan still needs to verify media requirements before import.

The worker and Ryokan each read every selected file and calculate its SHA-256 independently. Each uses one 512 KiB buffer. On Linux, each reader asks the kernel to read up to two 2 MiB windows ahead. If the filesystem ignores those hints, verification continues normally. Ryokan checks the last file first to reuse cached pages, then inspects the media in the original order.

Worker logs report transfer and piece checks separately from checksums and file sync. Ryokan logs checksum time, media inspection time and the total import attempt time in milliseconds. The total already includes both verification stages.

The default image command checks for committed jobs every 30 seconds while idle. It processes one job at a time. The worker samples verified bytes for the selected files every ten seconds after initialization. A transfer with no data yields after three minutes. A partial transfer yields after five minutes without another verified piece. A productive turn lasts up to one hour. All turns retain staged files, which the worker checks again on restart. A separate 90-minute watchdog bounds a wedged process.

Idle retries become eligible after five minutes, then fifteen minutes, then an hour. Other transfers can delay the actual start. A productive turn resets the delay. The worker saves the selection, verified byte count and retry time in `progress.json`. Wanted and Downloads show the last import check’s report. A transient process failure has a five-minute retry delay.

After three empty turns on an automatic stranded upgrade, Ryokan can check other public packs once per cooldown when automatic upgrades and failed-download retries are enabled. It requires the exact same episode set, fresh numbering and manifest checks, no competing owner, and an empty original transfer under the worker lock. Only the private worker can receive the replacement. The previous request is retained as `parked-request.json`. If no safe alternative exists the original retries. Progress reports never authorize import.

For automatic private upgrades, Ryokan also checks Matroska video headers as pieces arrive. It verifies the complete torrent piece against the saved manifest, including any bytes shared with neighboring files. A complete video track header and an independent FFprobe reading must agree that a selected episode falls below the configured target. Inconclusive headers continue through normal verification.

Ryokan asks the worker to pause that exact selection using `header-pause.json`. The updated worker stops the session and confirms zero uploaded bytes in `header-paused.json`. Ryokan rechecks the header under the worker lock, parks the request with its partial files intact and checks for another eligible pack covering the same episodes. The normal retry limits still apply. Replacements need full checksums, episode mapping, video, audio and selectable subtitle verification before import. Older workers ignore the pause request and continue to completion.

An invalid request or manifest produces a permanent `error.json` with `info_hash`, `reason`, and `retryable: false`. A corrected request needs a new job ID. The scanner leaves completed and held jobs in place. Ryokan can publish a permanent empty `cancelled` file in a job directory to stop that transfer. The worker keeps its staging files, closes its peer sessions, and skips that job on future scans. A cancellation takes precedence over a completion receipt.

The binary also accepts `--scan-once /spool` for one pass or `/spool/jobs/<id>` for one committed job. A missing job or a missing input is a no-op. Use a private spool with trusted writers. Only public, plain multi-file v1 torrents with an exact native manifest are supported. Private tracker packs and unresolved padding or symlink entries remain on hold.

## Local wire test

```sh
cargo build --locked --features loopback-fixture
python3 tests/transfer.py target/debug/ryokan-receive-only
```

The fixture adds loopback peers and disables DHT. The production build omits the fixture option. A synthetic seeder provides two selected files, and another peer requests a verified piece during transfer. The test checks the wire messages, skipped pieces, result hashes and restart behavior.
