"""Linux Docker smoke test. No AWS account or third-party Python packages."""
import gzip
import hashlib
import hmac
import os
from pathlib import Path
import queue
import socket
import subprocess
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer

IMAGE = "fluentd-s3:test"
REQUESTS = queue.Queue()


class Storage(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    attempts = 0

    def do_PUT(self):
        body = self.rfile.read(int(self.headers["Content-Length"]))
        Storage.attempts += 1
        self.send_response(503 if Storage.attempts == 1 else 200)
        self.send_header("Content-Length", "0")
        self.end_headers()
        REQUESTS.put((self.path, self.headers, body))


def verify(request, expected):
    path, headers, body = request
    assert path.startswith("/proxy/logs/host%3Dnode%201/") and path.endswith(".gz"), path
    assert gzip.decompress(body) == expected
    assert headers["x-amz-security-token"] == "test-token"
    date = headers["x-amz-date"]
    scope = date[:8] + "/auto/s3/aws4_request"
    auth = headers["Authorization"]
    assert auth.startswith(f"AWS4-HMAC-SHA256 Credential=test-id/{scope}, ")
    signed = auth.split("SignedHeaders=")[1].split(",")[0]
    fields = "".join(f"{name}:{headers[name]}\n" for name in signed.split(";"))
    canonical = f"PUT\n{path}\n\n{fields}\n{signed}\nUNSIGNED-PAYLOAD"
    digest = hashlib.sha256(canonical.encode()).hexdigest()
    message = f"AWS4-HMAC-SHA256\n{date}\n{scope}\n{digest}"
    key = b"AWS4test-secret"
    for part in scope.split("/"):
        key = hmac.digest(key, part.encode(), "sha256")
    assert auth.endswith("Signature=" + hmac.digest(key, message.encode(), "sha256").hex())


def docker(*args):
    return subprocess.check_output(["docker", *args], text=True).strip()


def wait_for(check):
    deadline = time.monotonic() + 15
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(0.1)
    raise TimeoutError(check)


def connect(port):
    try:
        return socket.create_connection(("127.0.0.1", port), timeout=5)
    except ConnectionRefusedError:
        return None


def test(directory, endpoint):
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    address = f"127.0.0.1:{port}"
    env = dict(LISTEN_ADDR=address, MAX_FILE_SIZE="128", S3_ENDPOINT=endpoint,
               S3_BUCKET="logs", S3_KEY="host={NODE}/{UUID}.gz", NODE="node 1",
               AWS_REGION="auto", AWS_ACCESS_KEY_ID="test-id",
               AWS_SECRET_ACCESS_KEY="test-secret", AWS_SESSION_TOKEN="test-token")
    args = [arg for k, v in env.items() for arg in ("-e", f"{k}={v}")]
    container = docker("run", "-d", "--network=host", "-v", f"{directory}:/data",
                       "--user", f"{os.getuid()}:{os.getgid()}", *args, IMAGE)
    try:
        wait_for(lambda: connect(port) is not None)
        with connect(port) as sock:
            line = bytes(range(256))
            frame = (b"\x94\xa1x\x01\x81\xa3log\xc5\x01\x00" + line +
                     b"\x81\xa5chunk\xa2id")
            sock.sendall(frame[:5])
            sock.sendall(frame[5:])
            assert sock.makefile("rb").read(8) == b"\x81\xa3ack\xa2id"
        first = REQUESTS.get(timeout=10)
        verify(first, line + b"\n")
        second = REQUESTS.get(timeout=10)
        verify(second, line + b"\n")
        assert first[0] == second[0] and first[2] == second[2]
        wait_for(lambda: not list(directory.glob("file-*")))

        # Exercise Docker's actual Fluentd driver and the on-disk restart path.
        docker("run", "--rm", "--log-driver=fluentd", "--log-opt",
               "fluentd-address=" + address, "--entrypoint=/bin/sh", IMAGE,
               "-c", "echo docker-log")
        wait_for(lambda: any(p.stat().st_size > 10 for p in directory.glob("*/active.gz")))
        docker("stop", container)
        assert list(directory.glob("*/ready.gz"))
        docker("start", container)
        verify(REQUESTS.get(timeout=10), b"docker-log\n")
        wait_for(lambda: not list(directory.glob("file-*")))
    finally:
        docker("logs", container)
        docker("rm", "-f", container)


if __name__ == "__main__":
    with HTTPServer(("127.0.0.1", 0), Storage) as server, tempfile.TemporaryDirectory() as tmp:
        threading.Thread(target=server.serve_forever, daemon=True).start()
        test(Path(tmp), f"http://127.0.0.1:{server.server_port}/proxy")
        server.shutdown()
