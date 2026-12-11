"""Send UDP datagrams (broadcast allowed) from source port 40000.

usage: send.py DST PORT COUNT INTERVAL_S PAYLOAD
Each datagram carries "PAYLOAD-<i>" so receivers can count per test case.
"""
import socket
import sys
import time

dst, port, count, interval, payload = (
    sys.argv[1],
    int(sys.argv[2]),
    int(sys.argv[3]),
    float(sys.argv[4]),
    sys.argv[5],
)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
s.bind(("", 40000))
for i in range(count):
    s.sendto(f"{payload}-{i}".encode(), (dst, port))
    if interval:
        time.sleep(interval)
