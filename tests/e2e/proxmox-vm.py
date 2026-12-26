#!/usr/bin/env python3
"""A virtual machine of Proxmox VE without a guest. Reads commands from standard input:

write OFFSET SIZE BYTE    writes to the disk as a guest would
backup ID [TIME]          makes a backup, incremental after the first one
quit
"""
import json, os, socket, subprocess, sys, time

disk, size = sys.argv[1], int(sys.argv[2])
path = "/tmp/qmp"
qemu = subprocess.Popen([
    "qemu-system-x86_64", "-machine", "pc,accel=tcg", "-S", "-display", "none", "-nodefaults", "-m", "64",
    "-id", "100", "-qmp", f"unix:{path},server=on,wait=off",
    "-blockdev", json.dumps({"driver": "raw", "node-name": "drive-scsi0", "file": {"driver": "file", "filename": disk}}),
    "-device", "virtio-scsi-pci,id=scsihw0", "-device", "scsi-hd,drive=drive-scsi0,bus=scsihw0.0,id=scsi0",
])
sock = socket.socket(socket.AF_UNIX)
for _ in range(100):
    try:
        sock.connect(path)
        break
    except OSError:
        time.sleep(0.1)
stream = sock.makefile("rw")


def call(name, **arguments):
    stream.write(json.dumps({"execute": name, "arguments": arguments}) + "\n")
    stream.flush()
    while True:
        answer = json.loads(stream.readline())
        if "return" in answer:
            return answer["return"]
        if "error" in answer:
            raise RuntimeError(answer["error"]["desc"])


stream.readline()
call("qmp_capabilities")
for line in sys.stdin:
    command, *args = line.split()
    try:
        if command == "quit":
            break
        if command == "write":
            offset, length, byte = args
            text = call("human-monitor-command", **{"command-line": f'qemu-io -d scsi0 "write -P {byte} {offset} {length}"'})
            assert not text, text
            print("written", flush=True)
        if command == "backup":
            when = int(args[1]) if len(args) > 1 else int(time.time())
            call("backup", **{
                "format": "pbs", "backup-file": os.environ["PBS_REPOSITORY"], "password": os.environ["PBS_PASSWORD"],
                "fingerprint": os.environ["PBS_FINGERPRINT"], "backup-id": args[0], "backup-time": when,
                "use-dirty-bitmap": True, "config-file": "/w/vm.conf", "devlist": "drive-scsi0",
            })
            while True:
                s = call("query-backup")
                if s["status"] != "active":
                    break
                time.sleep(0.1)
            print(json.dumps({k: s.get(k) for k in ("status", "errmsg", "total", "transferred", "reused", "dirty")}), flush=True)
    except RuntimeError as e:
        print(json.dumps({"status": "error", "errmsg": str(e)}), flush=True)
qemu.kill()
