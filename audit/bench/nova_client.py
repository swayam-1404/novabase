"""Minimal NovaDB wire-protocol client used only by the audit benchmarks.

The shipped `nova-client` opens a fresh TCP connection for every query, so this
client mirrors that behaviour for fair end-to-end measurements.
"""

import socket
import struct
import subprocess
import time

MAGIC_REQUEST = b"NVRQ"
MAGIC_RESPONSE = b"NVRS"
VERSION = 2
HEADER = 24


def crc32_nova(data: bytes) -> int:
    crc = 0xFFFFFFFF
    for index, byte in enumerate(data):
        if 20 <= index < 24:
            byte = 0
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ (0xEDB88320 & -(crc & 1))
    return (~crc) & 0xFFFFFFFF


def encode_request(query: str, request_id: int = 1, token: str | None = None) -> bytes:
    if token is None:
        payload = struct.pack(">I", 0xFFFFFFFF)
    else:
        raw = token.encode()
        payload = struct.pack(">I", len(raw)) + raw
    payload += query.encode()
    header = (
        MAGIC_REQUEST
        + struct.pack(">H", VERSION)
        + b"\x00\x00"
        + struct.pack(">Q", request_id)
        + struct.pack(">I", len(payload))
        + b"\x00\x00\x00\x00"
    )
    frame = bytearray(header + payload)
    frame[20:24] = struct.pack(">I", crc32_nova(bytes(frame)))
    return bytes(frame)


def read_exact(sock: socket.socket, count: int) -> bytes:
    chunks = []
    remaining = count
    while remaining:
        chunk = sock.recv(remaining)
        if not chunk:
            raise ConnectionError("connection closed mid-frame")
        chunks.append(chunk)
        remaining -= len(chunk)
    return b"".join(chunks)


def decode_response(data: bytes) -> tuple[int, str]:
    if len(data) < HEADER or data[:4] != MAGIC_RESPONSE:
        raise ValueError("invalid response magic")
    status = data[6]
    length = struct.unpack(">I", data[16:20])[0]
    if len(data) != HEADER + length:
        raise ValueError("invalid response length")
    stored = struct.unpack(">I", data[20:24])[0]
    if stored != crc32_nova(data):
        raise ValueError("response checksum mismatch")
    return status, data[HEADER:].decode("utf-8")


class NovaClient:
    def __init__(self, host="127.0.0.1", port=7400, timeout=60.0, token=None):
        self.host = host
        self.port = port
        self.timeout = timeout
        self.token = token
        self.request_id = 0

    def execute(self, query: str) -> str:
        self.request_id += 1
        frame = encode_request(query, self.request_id, self.token)
        with socket.create_connection((self.host, self.port), timeout=self.timeout) as sock:
            sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
            sock.settimeout(self.timeout)
            sock.sendall(frame)
            header = read_exact(sock, HEADER)
            length = struct.unpack(">I", header[16:20])[0]
            payload = read_exact(sock, length)
            status, text = decode_response(header + payload)
        if status != 0:
            raise RuntimeError(f"NovaDB error {status}: {text}")
        return text


class NovaServer:
    def __init__(self, executable: str, port: int, cwd=None):
        self.port = port
        self.process = subprocess.Popen(
            [executable, "--address", f"127.0.0.1:{port}", "serve"],
            cwd=cwd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        deadline = time.time() + 20
        while time.time() < deadline:
            if self.process.poll() is not None:
                raise RuntimeError("nova serve exited during startup")
            try:
                with socket.create_connection(("127.0.0.1", port), timeout=0.25):
                    return
            except OSError:
                time.sleep(0.05)
        raise RuntimeError("nova serve did not start in time")

    def stop(self):
        if self.process.poll() is None:
            self.process.kill()
        try:
            self.process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            pass
