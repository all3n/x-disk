#!/usr/bin/env python3
"""A minimal NFSv3 client over TCP with RPC record marking, for a protocol-level check.

usage: nfs-probe.py host port export [probe-file]
It speaks directly to the server: NULL to portmap / mountd / nfs, then MNT, GETATTR, ACCESS,
READDIR, LOOKUP, READ, WRITE and FSINFO. The mount is looked up by name (`a.txt`), and the
write lands in `probe-file`, which the drive holds; after the idle upload the script reads it
back from the drive to say whether the gateway gave the content over.
"""
import socket
import struct
import sys
import time

HOST, PORT, EXPORT = sys.argv[1], int(sys.argv[2]), sys.argv[3]
PORTMAP, MOUNT, NFS = 100000, 100005, 100003


class Xdr:
    def __init__(self, data=b""):
        self.data = data
        self.at = 0

    def u32(self):
        (value,) = struct.unpack_from(">I", self.data, self.at)
        self.at += 4
        return value

    def u64(self):
        (value,) = struct.unpack_from(">Q", self.data, self.at)
        self.at += 8
        return value

    def opaque(self):
        length = self.u32()
        raw = self.data[self.at : self.at + length]
        self.at += (length + 3) & ~3
        return raw

    def put_u32(self, value):
        self.data += struct.pack(">I", value)
        return self

    def put_u64(self, value):
        self.data += struct.pack(">Q", value)
        return self

    def put_opaque(self, raw):
        self.put_u32(len(raw))
        self.data += raw + b"\0" * ((4 - len(raw) % 4) % 4)
        return self

    put_str = put_opaque


sock = socket.create_connection((HOST, PORT), timeout=10)
xid = 0


def call(prog, vers, proc, args=b"", auth=b"\0\0\0\0" + struct.pack(">I", 0) + b"\0\0\0\0" + struct.pack(">I", 0)):
    """One RPC call; returns the result body, raising on an RPC-level rejection."""
    global xid
    xid += 1
    body = Xdr().put_u32(xid).put_u32(0).put_u32(2).put_u32(prog).put_u32(vers).put_u32(proc)
    body.data += auth + (args.data if isinstance(args, Xdr) else args)
    sock.sendall(struct.pack(">I", 0x80000000 | len(body.data)) + body.data)
    reply = b""
    # This server writes one reply as several records, each marked as complete. Everything
    # arrives back to back, so a short pause after a record marks the end of the reply.
    sock.settimeout(0.25)
    try:
        while True:
            head = b""
            while len(head) < 4:
                chunk = sock.recv(4 - len(head))
                if not chunk:
                    raise SystemExit("connection closed by the server")
                head += chunk
            (mark,) = struct.unpack(">I", head)
            length = mark & 0x7FFFFFFF
            part = b""
            while len(part) < length:
                chunk = sock.recv(length - len(part))
                if not chunk:
                    raise SystemExit("connection closed mid-reply")
                part += chunk
            reply += part
    except socket.timeout:
        pass
    sock.settimeout(10)
    r = Xdr(reply)
    got_xid, kind, reply_mark = r.u32(), r.u32(), r.u32()
    assert got_xid == xid, f"RPC xid mismatch: got {got_xid}, expected {xid}"
    assert kind == 1, f"not an RPC reply: {kind}"
    assert reply_mark == 0, f"RPC denied: reject_stat={reply_mark}"
    r.u32()  # verifier flavor
    r.opaque()  # verifier body
    state = r.u32()
    assert state == 0, f"RPC rejected: accept_state={state}"
    return r


def null(prog, vers):
    t = time.time()
    call(prog, vers, 0)
    return (time.time() - t) * 1000


def fattr(r):
    ftype, mode, nlink, uid, gid = r.u32(), r.u32(), r.u32(), r.u32(), r.u32()
    size, used = r.u64(), r.u64()
    rdata, wdata = r.u32(), r.u32()
    fsid, fileid = r.u64(), r.u64()
    at, mt, ct = (r.u32(), r.u32()), (r.u32(), r.u32()), (r.u32(), r.u32())
    return dict(type=ftype, mode=oct(mode), uid=uid, gid=gid, size=size, fileid=fileid, mtime=mt[0])


print(f"NULL  portmap v2 {null(PORTMAP, 2):.1f} ms | mountd v3 {null(MOUNT, 3):.1f} ms | nfs v3 {null(NFS, 3):.1f} ms")


def attrs_if_any(r):
    if r.u32() == 1:
        return fattr(r)
    return None


r = call(MOUNT, 3, 1, Xdr().put_str(EXPORT.encode()))  # MNT
status = r.u32()
assert status == 0, f"MNT status {status}"
root = r.opaque()
print(f"MNT {EXPORT}: ok, file handle {len(root)} bytes")

r = call(NFS, 3, 1, Xdr().put_opaque(root))  # GETATTR
assert r.u32() == 0
print("GETATTR root:", fattr(r))

r = call(NFS, 3, 4, Xdr().put_opaque(root).put_u32(0x1F))  # ACCESS
assert r.u32() == 0
attrs_if_any(r)
print("ACCESS root: granted", hex(r.u32()))

r = call(NFS, 3, 16, Xdr().put_opaque(root).put_u64(0).put_u64(0).put_u32(8192).put_u32(32768))  # READDIR
assert r.u32() == 0
attrs_if_any(r)
r.at += 8  # cookie verifier
names = []
while r.u32() == 1:  # an entry follows
    fileid, name, cookie = r.u64(), r.opaque(), r.u64()
    names.append(f"{name.decode()}#{fileid}")
eof = r.u32()
print("READDIR root:", names, "eof:", eof)

# The drives are directories under the export root; `a.txt` sits in the first of them.
r = call(NFS, 3, 3, Xdr().put_opaque(root).put_str(names[0].split("#")[0].encode()))  # LOOKUP
status = r.u32()
assert status == 0, f"LOOKUP {names[0]} status {status}"
site_handle = r.opaque()
attrs_if_any(r)
print(f"LOOKUP {names[0]}: ok")

r = call(NFS, 3, 3, Xdr().put_opaque(site_handle).put_str(b"a.txt"))  # LOOKUP
status = r.u32()
assert status == 0, f"LOOKUP status {status}"
handle = r.opaque()
attrs_if_any(r)
print(f"LOOKUP a.txt: ok, handle {len(handle)} bytes")

r = call(NFS, 3, 1, Xdr().put_opaque(handle))  # GETATTR
assert r.u32() == 0
print("GETATTR a.txt:", fattr(r))

r = call(NFS, 3, 6, Xdr().put_opaque(handle).put_u64(0).put_u32(1024))  # READ
assert r.u32() == 0
attrs_if_any(r)
count, eof, data = r.u32(), r.u32(), r.opaque()
print(f"READ a.txt at 0: {data!r} count={count} eof={eof}")

r = call(NFS, 3, 6, Xdr().put_opaque(handle).put_u64(5).put_u32(1024))  # READ from the middle
assert r.u32() == 0
attrs_if_any(r)
count, eof, data = r.u32(), r.u32(), r.opaque()
print(f"READ a.txt at 5: {data!r} count={count} eof={eof}")

original = open(sys.argv[4], "rb").read()
first = b"X" if original[:1] != b"X" else b"Y"
r = call(NFS, 3, 7, Xdr().put_opaque(handle).put_u64(0).put_u32(1).put_u32(2).put_opaque(first))  # WRITE
status = r.u32()
assert status == 0, f"WRITE status {status}"
if r.u32() == 1:  # weak cache consistency: the size and times from before the write
    r.at += 24
after = attrs_if_any(r)
count, committed = r.u32(), r.u32()
r.at += 8  # write verifier
print(f"WRITE a.txt at 0 ({first!r}): ok, count={count} committed={committed} size now {after and after['size']}")

r = call(NFS, 3, 1, Xdr().put_opaque(handle))  # GETATTR
assert r.u32() == 0
print("GETATTR a.txt right after the write:", fattr(r))
time.sleep(3.5)
now = open(sys.argv[4], "rb").read()
assert now == first + original[1:], f"backing file did not update: {now!r}"
print("backing file after the idle upload:", now, "| landed: True")

r = call(NFS, 3, 19, Xdr().put_opaque(root))  # FSINFO
assert r.u32() == 0
attrs_if_any(r)
rtmax, rtpref, rtmult, wtmax, wtpref, wtmult, dtpref = (r.u32() for _ in range(7))
print(f"FSINFO: rtmax={rtmax} rtpref={rtpref} wtmax={wtmax} wtpref={wtpref} dtpref={dtpref}")
sock.close()
