#!/usr/bin/env python3
"""Local S3-compatible N=1 evidence, using moto[server]==5.1.14 and boto3.

No production credentials are read. This does not qualify a real S3 provider,
multi-node restore, TLS, kernel crashes, or power-loss durability.
"""
import argparse
import base64
import hashlib
import json
import logging
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import time

import boto3
from botocore.config import Config
from moto.server import ThreadedMotoServer


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--root", required=True, type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve(strict=True)
    # Refuse an existing evidence directory; never overwrite or remove somebody else's data.
    args.root.mkdir(parents=True, exist_ok=False)
    for port in (29411, 29412):
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", port))
    logging.getLogger("werkzeug").setLevel(logging.ERROR)
    server = ThreadedMotoServer(ip_address="127.0.0.1", port=0, verbose=False)
    report = {"kind": "local_s3_compatible_n1", "passed": False, "phases": [],
              "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest()}
    started = time.monotonic()

    def expired(_signal, _frame):
        raise TimeoutError("S3 probe exceeded its 550-second invocation bound")

    previous_handler = signal.signal(signal.SIGALRM, expired)
    signal.alarm(550)
    try:
        server.start()
        host, port = server.get_host_and_port()
        endpoint = f"http://{host}:{port}"
        key, secret = secrets.token_hex(16), secrets.token_hex(32)
        bucket = "hiqlite-restore-probe"
        s3 = boto3.client("s3", endpoint_url=endpoint, region_name="us-east-1",
                          aws_access_key_id=key, aws_secret_access_key=secret,
                          config=Config(connect_timeout=5, read_timeout=10,
                                        retries={"max_attempts": 1}))
        s3.create_bucket(Bucket=bucket)
        env = os.environ.copy()
        for name in list(env):
            if name.startswith(("AWS_", "HQL_S3_", "HQL_BACKUP_", "ENC_KEY")):
                del env[name]
        env.update(HQL_S3_URL=endpoint, HQL_S3_BUCKET=bucket, HQL_S3_REGION="us-east-1",
                   HQL_S3_KEY=key, HQL_S3_SECRET=secret, HQL_S3_PATH_STYLE="true",
                   ENC_KEY_ACTIVE="probe", ENC_KEYS="probe/" +
                   base64.b64encode(secrets.token_bytes(32)).decode())
        data, object_file = args.root / "data", args.root / "object.txt"

        def phase(name, instruction=None, expected=0):
            child_env = env.copy()
            if instruction:
                child_env["HQL_BACKUP_RESTORE"] = instruction
            with (args.root / f"{name}-{len(report['phases'])}.log").open("wb") as log:
                result = subprocess.run([str(binary), name, str(data), str(object_file)],
                                        env=child_env, stdout=log, stderr=subprocess.STDOUT,
                                        timeout=100)
            report["phases"].append({"phase": name, "exit": result.returncode,
                                     "expected": expected})
            if result.returncode != expected:
                raise RuntimeError(f"{name}: exit {result.returncode}, expected {expected}")

        phase("prepare")
        object_name = object_file.read_text()
        encrypted = s3.get_object(Bucket=bucket, Key=object_name)["Body"].read()
        if encrypted.startswith(b"SQLite format 3"):
            raise RuntimeError("S3 object contains an unencrypted SQLite image")
        report["object_bytes"] = len(encrypted)
        report["object_sha256"] = hashlib.sha256(encrypted).hexdigest()
        instruction = "s3:" + object_name
        phase("restored", instruction)
        phase("repeat", instruction)
        phase("missing", "s3:missing-image")
        phase("preserved")
        report["passed"] = True
    except Exception as error:
        report["failure"] = str(error)
    finally:
        server.stop()
        signal.alarm(0)
        signal.signal(signal.SIGALRM, previous_handler)
        report["wall_seconds"] = time.monotonic() - started
        (args.root / "report.json").write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report))
    return 0 if report["passed"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
