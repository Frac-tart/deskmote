"""Protocol 2 loopback lab. Start the test host with --pair-accept."""
import base64
import hashlib
import hmac
import json
import os
from pathlib import Path
import socket
import struct
import sys
import time

from cryptography.hazmat.primitives import hashes
from cryptography.hazmat.primitives.asymmetric.x25519 import X25519PrivateKey, X25519PublicKey
from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305
from cryptography.hazmat.primitives.kdf.hkdf import HKDF

LABEL = b"deskmote-2 "
PORT = int(os.environ.get("LAB_PORT", "47600"))


def b64(data):
    return base64.b64encode(data).decode("ascii")


def decode(text):
    data = base64.b64decode(text, validate=True)
    assert len(data) == 32
    return data


class Client:
    def __init__(self, device="lab-1"):
        self.sock = socket.create_connection(("127.0.0.1", PORT), 5)
        self.device = device
        self.buffer = bytearray()
        self.tx = self.rx = None
        self.sent = self.received = 0
        self.limit = 4096

    def frame(self, message):
        plain = message if isinstance(message, bytes) else b"\x01" + json.dumps(message).encode()
        if self.tx is None:
            return struct.pack(">I", len(plain)) + plain
        header = struct.pack(">IB", len(plain) + 17, 3)
        sealed = self.tx.encrypt(self.sent.to_bytes(12, "big"), plain, header)
        self.sent += 1
        return header + sealed

    def send(self, **message):
        self.sock.sendall(self.frame(message))

    def need(self, n):
        while len(self.buffer) < n:
            data = self.sock.recv(min(65536, n - len(self.buffer)))
            if not data:
                raise EOFError
            self.buffer.extend(data)

    def ready(self):
        """届いている分だけ読む。1通そろったときだけ True（途中で待つと UDP の返事が止まる）"""
        size = 4 if len(self.buffer) < 4 else struct.unpack(">I", self.buffer[:4])[0] + 4
        data = self.sock.recv(size - len(self.buffer))
        if not data:
            raise EOFError
        self.buffer.extend(data)
        return len(self.buffer) >= 4 and len(self.buffer) == struct.unpack(">I", self.buffer[:4])[0] + 4

    def recv(self):
        self.need(4)
        length, = struct.unpack(">I", self.buffer[:4])
        assert 0 < length <= self.limit
        self.need(length + 4)
        frame = bytes(self.buffer)
        self.buffer.clear()
        body = frame[4:]
        if self.rx is not None:
            assert body[0] == 3
            body = self.rx.decrypt(self.received.to_bytes(12, "big"), body[1:], frame[:5])
            self.received += 1
        if body[0] == 2:
            self.rect = struct.unpack(">4f", body[1:17])
            assert all(0 <= v <= 100000 for v in self.rect) and min(self.rect[2:]) > 0
            return "video", body[17:]
        if body[0] in (4, 5):
            return ("audio" if body[0] == 4 else "blob"), body[1:]
        assert body[0] == 1
        message, = json.loads(body[1:]).items()
        return message

    def exchange(self, mode):
        private = X25519PrivateKey.generate()
        ck = private.public_key().public_bytes_raw()
        self.send(hello=dict(version=2, mode=mode, key=b64(ck)))
        kind, offer = self.recv()
        if kind == "denied":
            return offer["_0"]
        assert kind == "offer" and offer["version"] == 2
        assert "hostID" not in offer and "hostName" not in offer
        hk = decode(offer["key"])
        nc = os.urandom(32)
        self.send(reveal=dict(nonce=b64(nc)))
        kind, opened = self.recv()
        assert kind == "open"
        nh = decode(opened["nonce"])
        assert decode(offer["commit"]) == hashlib.sha256(LABEL + b"commit" + hk + ck + nh).digest()
        tag = bytes([2, 1 if mode == "auth" else 2])
        self.transcript = hashlib.sha256(LABEL + b"transcript" + tag + ck + hk + nc + nh).digest()
        shared = private.exchange(X25519PublicKey.from_public_bytes(hk))

        def expand(label, length=32):
            return HKDF(hashes.SHA256(), length, self.transcript, LABEL + label).derive(shared)

        self.tx = ChaCha20Poly1305(expand(b"c2h"))
        self.rx = ChaCha20Poly1305(expand(b"h2c"))
        self.udp_id = expand(b"udp id", 8)
        self.udp_tx = ChaCha20Poly1305(expand(b"udp c2h"))
        self.udp_rx = ChaCha20Poly1305(expand(b"udp h2c"))
        self.key = expand(b"register")
        self.code = f"{int.from_bytes(expand(b'code', 8), 'big') % 1000000:06d}"

    def proof(self, key, side):
        return hmac.digest(key, LABEL + side + self.transcript, "sha256")

    def welcome(self, key):
        kind, data = self.recv()
        assert kind == "welcome" and data["hostID"] and data["hostName"]
        assert hmac.compare_digest(decode(data["mac"]), self.proof(key, b"host"))
        self.limit = 16 * 1024 * 1024
        return data

    def closed(self):
        try:
            while True:
                self.recv()
        except (ConnectionError, EOFError):
            return True
        except socket.timeout:
            return False


def features(c, root, png):
    def wait(target, predicate=lambda value: True):
        deadline = time.monotonic() + 5
        while time.monotonic() < deadline:
            kind, value = c.recv()
            if kind == "video":
                c.send(ack=dict(sequence=int.from_bytes(value[:4], "big")))
            if kind == target and predicate(value):
                return value
            assert kind not in ("transferReply", "denied"), (kind, value)
        raise AssertionError(target)

    def select(source, width, height, actual=None):
        c.send(source={"_0": source})
        assert wait("source")["_0"] == (actual or source)
        assert wait("display") == dict(width=width, height=height)
        wait("video")

    c.send(listWindows={})
    windows = wait("windows")["_0"]
    assert [w["id"] for w in windows] == [1, 2]
    for i, icon in ((0, False), (1, True), (2, False), (99, False)):
        c.send(windowPreview=dict(id=i, icon=icon))
        reply = wait("windowPreview")
        assert reply["id"] == i and ("icon" in reply) == icon, reply.keys()
        assert 0 < len(reply["image"]) < 60000
    select(dict(window=dict(id=1)), 900, 600)
    c.send(moveTo=dict(x=12, y=34))
    wait("cursor", lambda p: p == dict(x=12, y=34, mx=0, my=-200))
    c.send(move=dict(dx=9999, dy=-999))
    wait("cursor", lambda p: p == dict(x=899, y=0, mx=9999, my=-1199))
    select(dict(window=dict(id=999)), 1920, 1080, dict(display={}))
    select(dict(virtualDisplay=dict(width=640, height=960, scale=2)), 640, 960)
    c.send(source={"_0": dict(virtualDisplay=dict(width=2049, height=800, scale=2))})
    c.send(ping={"_0": 90})
    while True:
        kind, value = c.recv()
        assert kind != "source"
        if kind == "pong":
            break
    select(dict(display={}), 1920, 1080)
    print("OK windows, coordinate conversion and virtual screen")

    c.send(targets={"_0": True})
    assert dict(x=600, y=300, width=120, height=40) in wait("targets")["_0"]
    select(dict(window=dict(id=1)), 900, 600)
    c.send(targets={"_0": False})
    select(dict(display={}), 1920, 1080)
    c.send(readText={})
    first = wait("text")["_0"]
    assert first["id"] and first["text"]
    c.send(replaceText=dict(id=first["id"], text="直した文\n2行目"))
    assert wait("textResult") == {"id": first["id"], "_1": "done"}
    c.send(readText={})
    second = wait("text")["_0"]
    assert second["text"] == "直した文\n2行目" and second["id"] > first["id"]
    c.send(replaceText=dict(id=first["id"], text="古い番号"))
    assert wait("textResult") == {"id": first["id"], "_1": "changed"}
    print("OK button positions and text editing")
    c.send(stream={"_0": dict(maxWidth=640, fps=120, bitrate=3000000)})
    # 新しいストリームの先頭から確認を止め、上限16枚で止まるか調べる。
    c.send(source={"_0": dict(window=dict(id=2))})
    assert wait("source")["_0"] == dict(window=dict(id=2))
    assert wait("display") == dict(width=1000, height=600)
    unacked = []
    deadline = time.monotonic() + 3
    while len(unacked) < 16:
        assert time.monotonic() < deadline
        kind, value = c.recv()
        if kind == "video":
            unacked.append(int.from_bytes(value[:4], "big"))
    time.sleep(.15)
    c.send(ping={"_0": 92})
    while True:
        kind, value = c.recv()
        assert kind != "video"
        if kind == "pong":
            break
    c.send(ack=dict(sequence=unacked[-1]))
    wait("video")
    select(dict(display={}), 1920, 1080)
    print("OK 120 fps acknowledgement limit")
    c.send(audio={"_0": True})
    first = wait("audio")
    assert len(first) > 4
    for _ in range(5):
        second = wait("audio")
        assert int.from_bytes(second[:4], "big") == int.from_bytes(first[:4], "big") + 1
        first = second
    wait("video")
    c.send(audio={"_0": False})
    c.send(ping={"_0": 91})
    wait("pong")
    for _ in range(3):
        kind, value = c.recv()
        assert kind != "audio"
        if kind == "video":
            c.send(ack=dict(sequence=int.from_bytes(value[:4], "big")))
    c.send(stream={"_0": dict(maxWidth=1280, fps=30, bitrate=6000000)})
    print("OK audio on/off during video")

    def result(i, state, value=None):
        expected = {"id": i, "_1": {state: {} if value is None else {"_0": value}}}
        got = wait("transferReply")
        assert got == expected, (got, expected)

    def start(i, content, size, failure=None):
        c.send(transfer={"_0": dict(id=i, content=content, size=size)})
        if failure:
            result(i, "failed", failure)
        else:
            result(i, "received", 0)

    def blob(i, data):
        c.sock.sendall(c.frame(struct.pack(">BI", 5, i) + data))

    def upload(i, content, data, broken=False):
        start(i, content, len(data))
        for offset in range(0, len(data), 32768):
            block = data[offset:offset+32768]
            blob(i, block)
            result(i, "received", offset + len(block))
        if broken:
            result(i, "failed", "broken")
        else:
            result(i, "done")

    def download(content, data):
        c.send(requestClipboard={})
        t = wait("transfer")["_0"]
        assert t["content"] == content and t["size"] == len(data)
        buf = bytearray()
        while True:
            c.send(transferReply={"id": t["id"], "_1": {"received": {"_0": len(buf)}}})
            if len(buf) == len(data):
                break
            chunk = wait("blob")
            assert int.from_bytes(chunk[:4], "big") == t["id"] and 4 < len(chunk) <= 32772
            buf.extend(chunk[4:])
        assert buf == data
        c.send(transferReply={"id": t["id"], "_1": {"done": {}}})

    text, image = dict(clipboardText={}), dict(clipboardPNG={})
    c.send(requestClipboard={})
    result(0, "failed", "empty")
    sample = ("試験" * 30000).encode()
    upload(1, text, sample)
    download(text, sample)
    upload(2, text, bytes([255]), True)
    upload(3, image, b"fake", True)
    download(text, sample)
    upload(4, image, png)
    download(image, png)
    start(5, text, (8 << 20) + 1, "tooLarge")
    print("OK text and PNG clipboard, malformed data and limits")

    def file(name):
        return dict(file=dict(name=name))

    upload(6, file("../escape\\...資:料\u202e\n.pdf. "), b"one")
    upload(7, file("資料.pdf"), b"two")
    assert (root / "資料.pdf").read_bytes() == b"one"
    assert (root / "資料 2.pdf").read_bytes() == b"two"
    upload(8, file("CON.txt"), b"")
    assert (root / "ファイル").read_bytes() == b""
    (root / "link").symlink_to("資料.pdf")
    upload(9, file("link"), b"three")
    assert (root / "link").read_bytes() == b"one"
    assert (root / "link 2").read_bytes() == b"three"
    start(10, file("large"), (4 << 30) + 1, "tooLarge")
    blob(999, b"x")
    result(999, "failed", "broken")
    start(11, file("over"), 1)
    blob(11, b"12")
    result(11, "failed", "broken")
    start(12, file("cancel"), 100)
    blob(12, b"x")
    result(12, "received", 1)
    start(13, file("busy"), 10, "busy")
    c.send(transferReply={"id": 12, "_1": {"cancelled": {}}})
    blob(12, b"x")
    print("OK file names, collision, link, overflow, unknown ID, cancellation")

    block = os.urandom(32768)
    start(14, file("speed"), len(block)*64)
    delays = []
    done = False
    for offset in range(0, 64, 4):
        start_time = time.monotonic()
        for _ in range(4):
            blob(14, block)
        c.send(moveTo=dict(x=100+offset, y=90))
        c.send(ping={"_0": offset})
        pending = 4
        pong = cursor = False
        while pending or not pong or not cursor:
            kind, value = c.recv()
            assert time.monotonic() - start_time < 2
            if kind == "video":
                c.send(ack=dict(sequence=int.from_bytes(value[:4], "big")))
            elif kind == "pong":
                assert value["_0"] == offset
                delays.append(time.monotonic() - start_time)
                pong = True
            elif kind == "cursor":
                cursor = value == dict(x=100+offset, y=90, mx=9999, my=-1199)
            elif kind == "transferReply":
                if "done" in value["_1"]:
                    assert offset == 60 and pending == 0
                    done = True
                else:
                    pending -= 1
                    assert value["_1"]["received"]["_0"] == (offset+4-pending)*len(block)
    if not done:
        result(14, "done")
    assert max(delays) < .5, delays
    assert (root / "speed").read_bytes() == block*64
    print(f"OK transfer with cursor and ping, max {max(delays)*1000:.1f} ms")
    start(15, file("disconnect"), 100)
    blob(15, b"x")
    result(15, "received", 1)
    assert list(root.glob(".*.part"))
    c.sock.close()
    for _ in range(100):
        if not list(root.glob(".*.part")):
            break
        time.sleep(.02)
    assert not list(root.glob(".*.part"))
    assert not any((root / name).exists() for name in ("over", "cancel", "busy", "disconnect", "large"))
    print("OK cleanup on disconnect")


def main():
    if len(sys.argv) > 2:
        for message in (dict(audio={"_0": True}), dict(listWindows={}), dict(requestClipboard={}),
                        dict(source={"_0": dict(display={})}),
                        dict(transfer={"_0": dict(id=1, content=dict(clipboardText={}), size=1)}),
                        struct.pack(">BI", 5, 1) + b"x"):
            bad = Client()
            assert bad.exchange("auth") is None
            bad.sock.sendall(bad.frame(message))
            assert bad.closed()

    for msg in (dict(move=dict(dx=1, dy=1)), dict(requestKeyframe={})):
        c = Client()
        c.send(**msg)
        assert c.closed()
    c = Client()
    c.sock.sendall(struct.pack(">I", 4097))
    assert c.closed()
    c = Client()
    c.send(hello=dict(version=1))
    assert c.recv() == ("denied", {"_0": "version"})
    print("OK pre-auth limits and version")

    c = Client()
    assert c.exchange("pair") is None
    c.send(pair=dict(deviceID=c.device, deviceName="Phone"))
    kind, confirm = c.recv()
    assert kind == "confirm"
    info = c.welcome(c.key)
    assert all(info[k] == confirm[k] for k in ("platform", "hostName"))
    if len(sys.argv) > 1:
        assert Path(sys.argv[1]).read_text(encoding="ascii").strip() == c.code
    assert Client().exchange("pair") == "pairingClosed"
    print("OK registration and single use")

    for device in (c.device, "unknown"):
        bad = Client(device)
        assert bad.exchange("auth") is None
        bad.send(auth=dict(deviceID=device, mac=b64(bad.proof(os.urandom(32), b"client"))))
        assert bad.recv() == ("denied", {"_0": "badKey"})
    for invalid in ("tamper", "plaintext", "order"):
        bad = Client()
        assert bad.exchange("auth") is None
        if invalid == "plaintext":
            bad.sock.sendall(struct.pack(">IB", 3, 1) + b"{}")
        else:
            msg = dict(auth=dict(deviceID=c.device, mac=b64(bad.proof(c.key, b"client"))))
            data = bytearray(bad.frame(msg if invalid == "tamper" else dict(ping={"_0": 1})))
            if invalid == "tamper":
                data[-1] ^= 1
            bad.sock.sendall(data)
        assert bad.closed()
    print("OK invalid keys, tamper, plaintext and order")

    e = Client()
    assert e.exchange("auth") is None
    e.send(auth=dict(deviceID=e.device, mac=b64(e.proof(c.key, b"client"))))
    welcome = e.welcome(c.key)
    assert welcome["hostID"] == info["hostID"] and c.closed()
    print("OK mutual authentication")
    if len(sys.argv) > 2:
        assert e.recv() == ("features", {"_0": dict(audio=True, clipboard=True, files=True, windows=True,
                                                    virtualDisplay=True, fast=True, targets=True, textEdit=True, maxFPS=120, previews=True)})
    seen, messages = [], {}

    def pump(seconds, ack):
        end = time.monotonic() + seconds
        start = len(seen)
        while time.monotonic() < end:
            e.sock.settimeout(max(.01, end - time.monotonic()))
            try:
                kind, value = e.recv()
            except socket.timeout:
                break
            messages[kind] = value
            if kind == "video":
                number, flags = struct.unpack(">IB", value[:5])
                seen.append(flags)
                if ack:
                    e.send(ack=dict(sequence=number))
        e.sock.settimeout(5)
        return len(seen) - start

    assert pump(1.5, False) == 4
    assert seen[0] == {"mac": 1, "windows": 3}[info["platform"]]
    e.send(ack=dict(sequence=struct.unpack(">I", messages["video"][:4])[0]))
    count = pump(3, True)
    assert count >= 60, count
    assert messages["display"] == dict(width=1920, height=1080)
    assert "cursorImage" in messages
    e.send(move=dict(dx=0, dy=-200))
    pump(.3, True)
    for down in (True, False):
        e.send(button={"_0": "left", "down": down, "clickCount": 1})
    pump(.4, True)
    assert messages["cursor"] == dict(x=960, y=340, mx=0, my=-200)
    assert messages["focus"]["editable"] and messages["focus"]["byClick"]
    if len(sys.argv) > 2:
        features(e, Path(sys.argv[2]), base64.b64decode(messages["cursorImage"]["png"]))
        e = Client()
        assert e.exchange("auth") is None
        e.send(auth=dict(deviceID=e.device, mac=b64(e.proof(c.key, b"client"))))
        e.welcome(c.key)
    e.send(move=dict(dx=1e300, dy=0))
    assert e.closed()
    print(f"OK video {count / 3:.1f} fps, cursor and input")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run without -O")
    main()
