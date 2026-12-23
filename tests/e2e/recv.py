"""Receive UDP datagrams on several ports until terminated.

usage: recv.py OUTFILE PORT...
Writes one line "<port> <source-ip> <payload>" per datagram. Reception happens
at socket level, so the kernel has already verified the UDP checksum.
"""
import select
import signal
import socket
import sys

out, ports = sys.argv[1], [int(p) for p in sys.argv[2:]]
signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
socks = {}
for p in ports:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4 * 1024 * 1024)
    s.bind(("", p))
    socks[s] = p
with open(out, "w") as f:
    # Ready marker: the harness waits for the file to exist before sending.
    f.flush()
    while True:
        r, _, _ = select.select(list(socks), [], [], 0.1)
        for s in r:
            data, addr = s.recvfrom(2048)
            f.write(f"{socks[s]} {addr[0]} {data.decode()}\n")
            f.flush()
