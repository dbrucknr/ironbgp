#!/usr/bin/env python3
"""Sends the router one datagram a second holding the time it was sent.

The capture at the router's interface records it. So a gap in the capture can
be told from a quiet session, and the capture's time compared with the clock
that requests are timed by. Runs in the speaker's network namespace.
"""

import socket
import time

sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
while True:
    try:
        sock.sendto(f"{time.time():.6f}".encode(), ("198.51.100.1", 9009))
    except OSError:
        pass  # The link is not up yet. A later gap shows in the capture.
    time.sleep(1.0 - time.time() % 1.0)
