"""Pin and scan the default packaged Helm image set before chart publication."""
import json
from pathlib import Path
import re
import subprocess
import sys
import yaml

CHART = Path("deploy/helm/hexdb")
OUT = Path("chart-scans")


def digest(ref):
    result = subprocess.check_output(["docker", "buildx", "imagetools", "inspect", ref], text=True)
    match = re.search(r"^Digest:\s+(sha256:[a-f0-9]{64})$", result, re.MULTILINE)
    if not match:
        raise ValueError(f"Missing index digest for {ref}")
    return match[1]


def images(obj):
    if isinstance(obj, dict):
        for key, value in obj.items():
            if key == "image":
                yield value
            else:
                yield from images(value)
    elif isinstance(obj, list):
        for item in obj:
            yield from images(item)


def render(scanner):
    args = ["helm", "template", "check", str(CHART), "--set", "clamav.enabled=" + ("true" if scanner else "false")]
    return sorted(images(list(yaml.safe_load_all(subprocess.check_output(args)))))


def check_report(report, arch):
    if report["Metadata"]["ImageConfig"]["architecture"] != arch:
        raise ValueError("Platform mismatch")
    if not any(r.get("Class") == "os-pkgs" and isinstance(r.get("Packages"), list)
               and r["Packages"] for r in report["Results"]):
        raise ValueError("Missing package inventory")
    def visit(value):
        if isinstance(value, dict):
            if value.get("Severity") in ("HIGH", "CRITICAL"):
                raise ValueError("High or critical finding, see scan artifact")
            for child in value.values():
                visit(child)
        elif isinstance(value, list):
            for child in value:
                visit(child)
    visit(report["Results"])


def scanner_archs(values):
    """The architectures the chart runs the scanner on: its node selector's, or both."""
    arch = ((values["clamav"].get("nodeSelector") or {}).get("kubernetes.io/arch"))
    if arch is None:
        return ("amd64", "arm64")
    if arch not in ("amd64", "arm64"):
        raise ValueError("Unsupported scanner architecture " + str(arch))
    return (arch,)


def main(version):
    if not re.fullmatch(r"[0-9][0-9A-Za-z.+-]*", version):
        raise ValueError("Invalid version")
    OUT.mkdir(exist_ok=True)
    path = CHART / "values.yaml"
    text = path.read_text()
    values = yaml.safe_load(text)
    app = values["image"]["repository"] + ":" + version
    scanner = values["clamav"]["image"]
    # The scanner is pinned and scanned only when the chart turns it on by default.
    # Off, its image stays the upstream tag, which an operator who enables it pulls.
    enabled = values["clamav"]["enabled"] is True
    pins = {"hexdb": app + "@" + digest(app)}
    if enabled:
        pins["clamav"] = scanner + "@" + digest(scanner)
    (OUT / "indexes.json").write_text(json.dumps(pins, indent=2))
    # Keep original tags for readability. Kubernetes pulls by digest.
    if enabled:
        text = text.replace("  image: " + scanner, "  image: " + pins["clamav"])
    text = text.replace('  tag: ""', '  tag: "' + pins["hexdb"].split(":", 1)[1] + '"', 1)
    path.write_text(text)
    with_scanner = sorted([pins["hexdb"], pins.get("clamav", scanner)])
    if render(True) != with_scanner or render(False) != [pins["hexdb"]]:
        raise ValueError("Unaccounted image or scanner profile drift")
    # HexDB runs on both architectures; the scanner only where the chart schedules it.
    archs = {"hexdb": ("amd64", "arm64"), "clamav": scanner_archs(values)}
    failed = []
    for name, ref in pins.items():
        for arch in archs[name]:
            report = OUT / f"{name}-{arch}.json"
            try:
                subprocess.run(["sh", "docker/trivy_scan.sh", ref, arch, str(report), "--list-all-pkgs"], check=True)
                check_report(json.loads(report.read_text()), arch)
            except (subprocess.CalledProcessError, KeyError, ValueError, OSError) as err:
                print(name, arch, err, file=sys.stderr)
                failed.append(report.name)
    if failed:
        raise SystemExit("Chart blocked by " + ", ".join(failed))


if __name__ == "__main__":
    main(sys.argv[1])
