#!/usr/bin/env python3
"""Log snowmeter MQTT measurements to CSV files.

Subscribes with ``mosquitto_sub`` (package mosquitto / mosquitto-clients), so only
the Python standard library is needed. Writes one CSV per month:

    <out>/snowmeter-YYYY-MM.csv   one row per state message (every 30 s)
    <out>/events-YYYY-MM.csv      device online/offline changes

Times are local ISO 8601 with UTC offset. Empty cells mean the device reported
no value (e.g. no valid reading, sensor missing).

Usage:
    tools/snowlog.py [--host 127.0.0.1] [--port 1883] [--out data]

Load later e.g. with pandas:
    pd.concat(pd.read_csv(f, parse_dates=["time"]) for f in sorted(glob("data/snowmeter-*.csv")))
"""

import argparse
import csv
import json
import signal
import subprocess
import sys
import time
from datetime import datetime
from pathlib import Path

# JSON key in the state message -> CSV column
FIELDS = {
    "depth": "depth_cm",
    "distance": "distance_cm",
    "amp": "amplitude",
    "temp": "lidar_temp_c",
    "valid": "valid_pct",
    "rssi": "rssi_dbm",
    "enc_temp": "enclosure_temp_c",
    "enc_hum": "enclosure_humidity_pct",
}
STATE_COLUMNS = ["time", "device", *FIELDS.values()]
EVENT_COLUMNS = ["time", "device", "status"]


def now() -> datetime:
    return datetime.now().astimezone().replace(microsecond=0)


def append_row(path: Path, columns: list[str], row: dict) -> None:
    """Append one row, writing the header first if the file is new."""
    new = not path.exists() or path.stat().st_size == 0
    with path.open("a", newline="") as f:
        w = csv.DictWriter(f, fieldnames=columns, extrasaction="ignore")
        if new:
            w.writeheader()
        w.writerow(row)


def handle(line: str, out: Path) -> None:
    # mosquitto_sub -F '%r %t %p': retained-flag topic payload
    try:
        retained, topic, payload = line.rstrip("\n").split(" ", 2)
    except ValueError:
        return
    parts = topic.split("/")
    if len(parts) != 3 or parts[0] != "snowmeter":
        return
    _, device, kind = parts
    t = now()
    month = t.strftime("%Y-%m")

    if kind == "state":
        try:
            data = json.loads(payload)
        except json.JSONDecodeError:
            print(f"bad JSON from {device}: {payload!r}", file=sys.stderr)
            return
        row = {"time": t.isoformat(), "device": device}
        for key, col in FIELDS.items():
            v = data.get(key)
            row[col] = "" if v is None else v
        append_row(out / f"snowmeter-{month}.csv", STATE_COLUMNS, row)
    elif kind == "status" and retained == "0":
        # the retained copy on (re)subscribe is old news; log only live changes
        append_row(
            out / f"events-{month}.csv",
            EVENT_COLUMNS,
            {"time": t.isoformat(), "device": device, "status": payload},
        )
        print(f"{t.isoformat()} {device} {payload}", flush=True)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--host", default="127.0.0.1", help="MQTT broker (default 127.0.0.1)")
    ap.add_argument("--port", default="1883")
    ap.add_argument("--out", default=str(Path(__file__).resolve().parent.parent / "data"),
                    help="output directory (default: <project>/data)")
    args = ap.parse_args()

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    cmd = ["mosquitto_sub", "-h", args.host, "-p", args.port,
           "-t", "snowmeter/+/state", "-t", "snowmeter/+/status",
           "-F", "%r %t %p", "-k", "60"]

    stopping = False

    def stop(*_):
        nonlocal stopping
        stopping = True
        raise KeyboardInterrupt

    signal.signal(signal.SIGTERM, stop)
    print(f"logging to {out.resolve()}", flush=True)

    while not stopping:
        try:
            with subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True, bufsize=1) as proc:
                assert proc.stdout is not None
                for line in proc.stdout:
                    handle(line, out)
                proc.wait()
            print(f"mosquitto_sub exited ({proc.returncode}), retrying in 10 s", file=sys.stderr, flush=True)
            time.sleep(10)
        except KeyboardInterrupt:
            break
        except FileNotFoundError:
            sys.exit("mosquitto_sub not found - install the mosquitto client tools")


if __name__ == "__main__":
    main()
