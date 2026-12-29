"""Check the ClamAV image: no fixable High or Critical flaw, and it catches a test virus.

    python3 deploy/clamav/check.py <image> [report.json]

The image must be in the local Docker. The Trivy report is kept in report.json
(clamav-scan.json by default). In GitHub Actions, the ClamAV version is written as
the step's `version` output.
"""
import json
import os
from pathlib import Path
import re
import socket
import struct
import subprocess
import sys
import time

TRIVY = os.environ.get("TRIVY", "aquasec/trivy:0.76.2")
CONF = Path(__file__).resolve().parent / "clamd.conf"
START_SECONDS = 180
# In two halves, so this file isn't itself reported as the test virus.
EICAR = (r"X5O!P%@AP[4\PZX54(P^)7CC)7}$EICAR-STANDARD-" + "ANTIVIRUS-TEST-FILE!$H+H*").encode()


def serious(report):
    """The report's High and Critical findings: those with a fix, and those without."""
    results = report.get("Results") or []
    if not any(r.get("Class") == "os-pkgs" and r.get("Packages") for r in results):
        raise ValueError("The report has no package inventory")
    found = [v for r in results for v in r.get("Vulnerabilities") or [] if v["Severity"] in ("HIGH", "CRITICAL")]
    return [v for v in found if v.get("FixedVersion")], [v for v in found if not v.get("FixedVersion")]


def scan(image, report):
    out = subprocess.run(
        ["docker", "run", "--rm", "-v", "/var/run/docker.sock:/var/run/docker.sock", TRIVY, "image", "--quiet", "--image-src", "docker",
         "--scanners", "vuln", "--format", "json", "--list-all-pkgs", image],
        check=True, stdout=subprocess.PIPE).stdout
    report.write_bytes(out)
    fixable, unfixed = serious(json.loads(out))
    for label, found in (("fix available", fixable), ("no fix yet", unfixed)):
        for v in found:
            print(f"{v['Severity']} {v['VulnerabilityID']} {v['PkgName']} {v['InstalledVersion']} ({label}: {v.get('FixedVersion') or '-'})")
    if fixable:
        raise SystemExit(f"{len(fixable)} High or Critical finding(s) have a fix: not publishing this image")
    print(f"Scan passed: no fixable High or Critical finding ({len(unfixed)} without a fix)")


def ask(port, command, content=None):
    """Send clamd one command (with a stream's content, for INSTREAM) and return its answer."""
    with socket.create_connection(("127.0.0.1", port), timeout=60) as s:
        s.sendall(b"z" + command + b"\0")
        if content is not None:
            s.sendall(struct.pack(">I", len(content)) + content + struct.pack(">I", 0))
        answer = b""
        while not answer.endswith(b"\0"):
            piece = s.recv(4096)
            if not piece:
                break
            answer += piece
    return answer.rstrip(b"\0").decode()


def wait_for(port, name):
    end = time.monotonic() + START_SECONDS
    while time.monotonic() < end:
        try:
            if ask(port, b"PING") == "PONG":
                return
        except OSError:
            pass
        # The start script keeps waiting for a clamd that refused its configuration.
        logs = subprocess.run(["docker", "logs", name], stdout=subprocess.PIPE, stderr=subprocess.STDOUT).stdout
        if re.search(rb"^ERROR: ", logs, re.MULTILINE):
            break
        time.sleep(2)
    subprocess.run(["docker", "logs", "--tail", "50", name])
    raise SystemExit("clamd didn't start")


def exercise(image):
    """Start the image as HexDB's Compose file and chart do, and scan as HexDB does."""
    # The updater runs against the packages just upgraded; it isn't asked to download,
    # since ClamAV's servers limit how often shared addresses may.
    subprocess.run(["docker", "run", "--rm", "--entrypoint", "freshclam", image, "--version"], check=True)
    name = f"hexdb-clamav-check-{os.getpid()}"
    subprocess.run(["docker", "run", "-d", "--name", name, "-p", "127.0.0.1::3310", "-e", "CLAMAV_NO_FRESHCLAMD=true",
                    "-v", f"{CONF}:/etc/clamav/clamd.conf:ro", image], check=True, stdout=subprocess.DEVNULL)
    try:
        port = int(subprocess.check_output(["docker", "port", name, "3310/tcp"], text=True).split()[0].rsplit(":", 1)[1])
        wait_for(port, name)
        version = ask(port, b"VERSION")
        clean, infected = ask(port, b"INSTREAM", b"A clean file.\n"), ask(port, b"INSTREAM", EICAR)
        print(f"{version}\nclean file: {clean}\ntest virus: {infected}")
        if clean != "stream: OK" or not re.fullmatch(r"stream: \S*eicar\S* FOUND", infected, re.IGNORECASE):
            raise SystemExit("clamd gave a wrong verdict")
    finally:
        subprocess.run(["docker", "rm", "-f", "-v", name], stdout=subprocess.DEVNULL)
    match = re.match(r"ClamAV (\d+\.\d+\.\d+)/", version)
    if not match:
        raise SystemExit("No ClamAV version in " + version)
    return match[1]


if __name__ == "__main__":
    scan(sys.argv[1], Path(sys.argv[2] if len(sys.argv) > 2 else "clamav-scan.json"))
    found = exercise(sys.argv[1])
    if os.environ.get("GITHUB_OUTPUT"):
        with open(os.environ["GITHUB_OUTPUT"], "a") as f:
            f.write(f"version={found}\n")
