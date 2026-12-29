"""Offline BEP3 wire test. Invoke with the path to the loopback-fixture binary."""
import hashlib
import json
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

PROGRAM = Path(sys.argv[1]).resolve()
PIECE = 16 * 1024
PACK = "Seasons"
NAMES = ["existing.mkv", "episode-two.mkv", "side.mkv", "episode-four.mkv"]
# File 1 straddles the start of the skipped file. Its shared boundary is necessary.
CONTENTS = [bytes([i]) * length for i, length in enumerate([PIECE, 2 * PIECE - 1, PIECE + 1, PIECE])]
ALL_BYTES = b"".join(CONTENTS)


def bencode(value):
    if isinstance(value, int):
        return b"i%d" % value + b"e"
    if isinstance(value, bytes):
        return str(len(value)).encode() + b":" + value
    if isinstance(value, dict):
        return b"d" + b"".join(bencode(k) + bencode(v) for k, v in sorted(value.items())) + b"e"
    return b"l" + b"".join(map(bencode, value)) + b"e"


def read_exact(sock, amount):
    data = bytearray()
    while len(data) < amount:
        part = sock.recv(amount - len(data))
        if not part:
            raise EOFError()
        data.extend(part)
    return bytes(data)


def send(sock, kind, payload=b""):
    sock.sendall(struct.pack(">IB", len(payload) + 1, kind) + payload)


def receive(sock):
    length, = struct.unpack(">I", read_exact(sock, 4))
    assert length <= 2 * PIECE
    if not length:
        return -1, b""
    message = read_exact(sock, length)
    return message[0], message[1:]


info = {
    b"files": [{b"length": len(data), b"path": [name.encode()]} for name, data in zip(NAMES, CONTENTS)],
    b"name": PACK.encode(),
    b"piece length": PIECE,
    b"pieces": b"".join(hashlib.sha1(ALL_BYTES[i:i + PIECE]).digest() for i in range(0, len(ALL_BYTES), PIECE)),
}
digest = hashlib.sha1(bencode(info)).digest()
selected = [{"index": i, "name": PACK + "/" + NAMES[i], "size": len(CONTENTS[i])} for i in [1, 3]]
request = {"info_hash": digest.hex(), "files": selected}


class Peer:
    def __init__(self, port_hook):
        self.socket = socket.socket()
        self.socket.bind(("127.0.0.1", 0))
        self.socket.listen()
        self.socket.settimeout(20)
        self.address = "127.0.0.1:%d" % self.socket.getsockname()[1]
        self.errors = []
        self.hook = port_hook
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        try:
            with self.socket, self.socket.accept()[0] as conn:
                conn.settimeout(15)
                hs = read_exact(conn, 68)
                assert hs[28:48] == digest
                conn.sendall(hs[:20] + bytes(8) + digest + hashlib.sha1(self.hook.__name__.encode()).digest())
                self.hook(conn)
        except Exception as exc:
            self.errors.append(exc)


def check_header_pause(job):
    hint = job / "header-pause.json"
    ack = job / "header-paused.json"
    expected = {"request": request, "uploaded_bytes": 0}
    assert json.loads(ack.read_bytes()) == expected
    assert (job / "staging").is_dir()
    assert not any((job / path).exists() for path in ["output", "result.json", "error.json"])
    assert json.loads((job / "selection.json").read_bytes()) == request
    progress = job / "progress.json"
    saved = json.loads(progress.read_bytes())
    assert saved["partial"] and saved["checked"] > 0 and saved["request"] == request

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(0.2)
        command = [PROGRAM, job, "127.0.0.1:%d" % listener.getsockname()[1]]
        stamp = ack.stat().st_mtime_ns
        subprocess.run(command, check=True, timeout=5)
        subprocess.run([PROGRAM, "--scan-once", job.parent.parent], check=True, timeout=5)
        assert ack.stat().st_mtime_ns == stamp
        ack.write_text(json.dumps(dict(expected, uploaded_bytes=1)))
        assert subprocess.run(command, timeout=5, capture_output=True).returncode != 0

        # A crash before publishing the receipt, even during idle backoff.
        ack.unlink()
        now = int(time.time())
        progress.write_text(json.dumps(dict(saved, sampled_at=now, idle_turns=1, retry_at=now + 300)))
        hint.write_text(json.dumps(dict(request, files=selected[::-1])))
        subprocess.run(command, check=True, timeout=5)
        assert not ack.exists()
        hint.write_bytes((job / "request.json").read_bytes())
        subprocess.run(command, check=True, timeout=8)
        assert json.loads(ack.read_bytes()) == expected
        try:
            listener.accept()
        except socket.timeout:
            pass
        else:
            raise AssertionError("worker contacted a peer while acknowledging a partial job")

    # Policy changed. Resume the same pieces, ignoring a non-private hint.
    ack.unlink()
    progress.write_text(json.dumps(saved))
    hint.unlink()
    hint.symlink_to("request.json")


def test(directory, header_pause=False):
    job = directory / "jobs" / ("e" * 32)
    job.mkdir(parents=True)
    subprocess.run([PROGRAM, job], check=True)
    assert list(job.iterdir()) == []
    # Stage metainfo first, as the application does before its durable DB commit.
    (job / "source.torrent").write_bytes(bencode({b"announce": b"http://127.0.0.1:1/unused", b"info": info}))
    subprocess.run([PROGRAM, job], check=True)
    assert len(list(job.iterdir())) == 1
    subprocess.run([PROGRAM, "--scan-once", directory], check=True)
    invalid = job.with_name("9" * 32)
    invalid.mkdir()
    (invalid / "source.torrent").write_bytes((job / "source.torrent").read_bytes())
    bad = dict(request, files=[dict(selected[0], index=0)])
    (invalid / "request.json").write_text(json.dumps(bad))
    subprocess.run([PROGRAM, "--scan-once", directory], check=True)
    error = json.loads((invalid / "error.json").read_bytes())
    assert error["info_hash"] == request["info_hash"] and error["retryable"] is False
    assert not (invalid / "output").exists() and not (invalid / "staging").exists()
    held = (invalid / "error.json").stat().st_mtime_ns
    subprocess.run([PROGRAM, "--scan-once", directory], check=True)
    assert (invalid / "error.json").stat().st_mtime_ns == held
    (job / "request.json").write_text(json.dumps(request))
    if header_pause:
        # A different selection must not pause this transfer.
        (job / "header-pause.json").write_text(json.dumps(bad))

    first_piece = []
    interrupted = threading.Event()

    def serve_until_interrupted(sock):
        send(sock, 5, b"\xf8")
        send(sock, 1)
        while True:
            kind, data = receive(sock)
            if kind != 6:
                continue
            index, start, size = struct.unpack(">III", data)
            assert index in (1, 2, 4)
            offset = index * PIECE + start
            send(sock, 7, data[:8] + ALL_BYTES[offset:offset + size])
            first_piece.append(index)
            assert interrupted.wait(20)
            return

    first = Peer(serve_until_interrupted)
    child = subprocess.Popen([PROGRAM, job, first.address])
    try:
        for _ in range(100):
            if first_piece:
                path = job / "staging" / PACK / NAMES[3 if first_piece[0] == 4 else 1]
                offset = PIECE if first_piece[0] == 2 else 0
                if path.exists() and path.read_bytes()[offset:offset+5] in [bytes([1])*5, bytes([3])*5]:
                    break
            time.sleep(0.05)
        else:
            raise AssertionError("worker did not stage a complete piece")
        if header_pause:
            (job / "header-pause.json").write_bytes((job / "request.json").read_bytes())
            assert child.wait(timeout=16) == 0
        else:
            child.kill()
            child.wait(timeout=3)
    finally:
        interrupted.set()
        if child.poll() is None:
            child.kill()
            child.wait()
    first.thread.join(3)
    assert not first.errors
    if header_pause:
        check_header_pause(job)
    assert not (job / "result.json").exists() and not (job / "output").exists()
    supplied = set()
    requested_upload = threading.Event()
    requested_upload.set()
    rejected_upload = threading.Event()
    received_upload = []

    def seed(sock):
        send(sock, 5, b"\xf8")
        send(sock, 1)
        try:
            while True:
                kind, data = receive(sock)
                if kind != 6:
                    continue
                index, start, size = struct.unpack(">III", data)
                assert index in (1, 2, 4), index
                assert index != first_piece[0], "verified retained piece requested again"
                if not rejected_upload.is_set():
                    assert rejected_upload.wait(10), "peer did not reject upload request"
                offset = index * PIECE + start
                send(sock, 7, data[:8] + ALL_BYTES[offset:offset + size])
                supplied.add(index)
        except (EOFError, ConnectionResetError):
            return

    def try_upload(sock):
        # Send a request for a piece which the receiver already has while it still needs others.
        send(sock, 5, bytes(1))
        send(sock, 2)
        assert requested_upload.wait(10)
        time.sleep(0.2)
        send(sock, 6, struct.pack(">III", first_piece[0], 0, PIECE))
        try:
            while True:
                kind, data = receive(sock)
                if kind in (4, 5, 7):
                    received_upload.append((kind, len(data)))
        except (EOFError, ConnectionResetError):
            rejected_upload.set()

    seeder, leecher = Peer(seed), Peer(try_upload)
    result = subprocess.run([PROGRAM, job, seeder.address, leecher.address], capture_output=True, timeout=35)
    assert result.returncode == 0, result.stderr.decode()
    for peer in [seeder, leecher]:
        peer.thread.join(3)
        assert not peer.errors, peer.errors
    assert supplied | set(first_piece) == {1, 2, 4} and rejected_upload.is_set() and received_upload == []
    receipt = json.loads((job / "result.json").read_bytes())
    assert receipt == {"info_hash": digest.hex(), "uploaded_bytes": 0, "files": [
        dict(f, sha256=hashlib.sha256(CONTENTS[f["index"]]).hexdigest()) for f in selected]}
    exported = [p.relative_to(job / "output").as_posix() for p in (job / "output").rglob("*") if p.is_file()]
    assert sorted(exported) == sorted(f["name"] for f in selected)
    for f in selected:
        assert (job / "output" / f["name"]).read_bytes() == CONTENTS[f["index"]]
    saved = (job / "result.json").stat().st_mtime_ns
    subprocess.run([PROGRAM, job], check=True)
    assert (job / "result.json").stat().st_mtime_ns == saved
    (job / "request.json").write_text(json.dumps(dict(request, files=selected[::-1])))
    assert subprocess.run([PROGRAM, job], capture_output=True).returncode != 0


def test_cancel(directory):
    jobs = directory / "jobs"
    jobs.mkdir()

    def setup(name):
        path = jobs / (name * 32)
        path.mkdir()
        (path / "source.torrent").write_bytes(bencode({b"info": info}))
        (path / "request.json").write_text(json.dumps(request))
        return path

    before = setup("a")
    (before / "cancelled").touch()
    subprocess.run([PROGRAM, before], check=True, timeout=3)
    subprocess.run([PROGRAM, "--scan-once", directory], check=True, timeout=3)
    assert not (before / "selection.json").exists() and not (before / "staging").exists()

    active = setup("b")
    delivered = threading.Event()
    disconnected = threading.Event()

    def partial(sock):
        send(sock, 5, b"\xf8")
        send(sock, 1)
        try:
            while True:
                kind, data = receive(sock)
                if kind == 6 and not delivered.is_set():
                    index, start, size = struct.unpack(">III", data)
                    offset = index * PIECE + start
                    send(sock, 7, data[:8] + ALL_BYTES[offset:offset + size])
                    delivered.set()
        except (EOFError, ConnectionResetError):
            disconnected.set()

    peer = Peer(partial)
    process = subprocess.Popen([PROGRAM, active, peer.address])
    try:
        assert delivered.wait(8)
        (active / "cancelled").touch()
        assert process.wait(timeout=8) == 0
        assert disconnected.wait(3)
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
    assert not peer.errors and (active / "staging").is_dir()
    assert not (active / "output").exists() and not (active / "result.json").exists()
    snapshot = {p: p.stat().st_mtime_ns for p in active.rglob("*")}
    subprocess.run([PROGRAM, "--scan-once", directory], check=True, timeout=3)
    subprocess.run([PROGRAM, active], check=True, timeout=3)
    assert {p: p.stat().st_mtime_ns for p in active.rglob("*")} == snapshot


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        test(Path(directory).resolve())
    with tempfile.TemporaryDirectory() as directory:
        test(Path(directory).resolve(), header_pause=True)
    print("Verified exact header pause, idle restart without peer contact, and private piece reuse.")
    with tempfile.TemporaryDirectory() as directory:
        test_cancel(Path(directory).resolve())
    print("Verified cancellation before and during transfer, closed peers, and retained staged files.")
    print("Verified selected pieces, shared boundary, zero payload upload during partial resume, output hashes, final restart, and selection binding.")
