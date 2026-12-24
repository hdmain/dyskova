"""Forwards a port, notes every connection, and can stop answering like a blocked port.

port-proxy.py LISTEN TARGET LOG BLOCK: while the file BLOCK exists, running connections are
cut and new ones get no answer. LOG gets a line with the time for each connection."""
import os, socket, sys, threading, time

listen, target, log, block = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3], sys.argv[4]
blocked = lambda: os.path.exists(block)


def close(*socks):
    for s in socks:
        try:
            s.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass


def pump(a, b):
    a.settimeout(0.2)
    while not blocked():
        try:
            data = a.recv(65536)
        except TimeoutError:
            continue
        except OSError:
            break
        if not data:
            break
        try:
            b.sendall(data)
        except OSError:
            break
    close(a, b)


def serve(client):
    if blocked():
        time.sleep(1)  # Shorter than a real time-out, so the test does not take minutes.
        client.close()
        return
    server = socket.create_connection(("127.0.0.1", target))
    reader = threading.Thread(target=pump, args=(server, client), daemon=True)
    reader.start()
    pump(client, server)
    reader.join()
    client.close()
    server.close()


with socket.create_server(("127.0.0.1", listen), backlog=50) as door:
    while True:
        client, _ = door.accept()
        with open(log, "a") as f:
            f.write(f"{time.time():.1f} {'blocked' if blocked() else 'open'}\n")
        threading.Thread(target=serve, args=(client,), daemon=True).start()
