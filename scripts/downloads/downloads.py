"""Record how often HexDB was downloaded, from the public counters of the places it's published.

HexDB itself reports nothing: these are the registries' own numbers. Most count every download,
people and machines alike (mirrors, scanners, CI), so a jump on a release day is mostly machines.

    python scripts/downloads/downloads.py <folder>

Adds today's totals to <folder>/downloads.json and writes <folder>/report.json, a table for the
daily digest (security.digest.tables). .github/workflows/downloads.yml runs it each day and keeps
the folder on the `metrics` branch. GITHUB_TOKEN, if set, is used for GitHub's API.
"""

import datetime as dt
import json
import os
import pathlib
import sys
import time
import urllib.request

REPO = "dreaminhex/hexdb"
KEEP_DAYS = 400
FIRST_NPM_DAY = dt.date(2026, 9, 1)

# (key, name in the report). Each key's total is recorded once a day.
SOURCES = [
    ("github_windows", "GitHub: Windows installer and zip"),
    ("github_macos", "GitHub: macOS"),
    ("github_linux", "GitHub: Linux (tar.gz, deb)"),
    ("docker_hub", "Docker Hub pulls"),
    ("npm", "npm"),
    ("pypi", "PyPI (without mirrors)"),
    ("nuget_client", "NuGet: HexDB.Client"),
    ("nuget_ef", "NuGet: HexDB.EntityFrameworkCore"),
    ("open_vsx", "Open VSX"),
    ("vscode", "VS Code Marketplace"),
]


def get(url, body=None, headers=None):
    """The JSON at `url`; tried three times."""
    headers = {"User-Agent": "download-counts/1.0", "Accept": "application/json", **(headers or {})}
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    for attempt in range(3):
        try:
            with urllib.request.urlopen(urllib.request.Request(url, data, headers), timeout=20) as answer:
                return json.load(answer)
        except Exception:
            if attempt == 2:
                raise
            time.sleep(3 * (attempt + 1))


def platform_of(asset):
    """Which platform a release file is for; None for checksums, scan reports and the like."""
    if asset.endswith(".msi") or "windows" in asset and asset.endswith(".zip"):
        return "github_windows"
    if asset.endswith(".dmg") or "apple-darwin" in asset:
        return "github_macos"
    if asset.endswith(".deb") or "linux" in asset and asset.endswith(".tar.gz"):
        return "github_linux"
    return None


def github():
    token = os.environ.get("GITHUB_TOKEN")
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    totals = {"github_windows": 0, "github_macos": 0, "github_linux": 0}
    page = 1
    while True:
        releases = get(f"https://api.github.com/repos/{REPO}/releases?per_page=100&page={page}", headers=headers)
        for release in releases:
            for asset in release["assets"]:
                if platform := platform_of(asset["name"]):
                    totals[platform] += asset["download_count"]
        if len(releases) < 100:
            return {"totals": totals}
        page += 1


def by_day(key, days):
    """A source that counts by day itself: `days` is {ISO date: downloads}."""
    return {"totals": {key: sum(days.values())}, "daily": {key: days}}


def npm(today):
    # The registry answers at most 18 months at once.
    start = max(FIRST_NPM_DAY, today - dt.timedelta(days=540))
    end = today - dt.timedelta(days=1)
    answer = get(f"https://api.npmjs.org/downloads/range/{start}:{end}/@{REPO}")
    return by_day("npm", {d["day"]: d["downloads"] for d in answer["downloads"]})


def pypi():
    answer = get("https://pypistats.org/api/packages/hexdb/overall?mirrors=false")
    found = by_day("pypi", {d["date"]: d["downloads"] for d in answer["data"]})
    # It keeps 180 days, so the sum isn't a total.
    del found["totals"]
    return found


def nuget():
    found = {}
    for key, package in (("nuget_client", "HexDB.Client"), ("nuget_ef", "HexDB.EntityFrameworkCore")):
        data = get(f"https://azuresearch-usnc.nuget.org/query?q=packageid:{package}")["data"]
        found[key] = data[0]["totalDownloads"]
    return {"totals": found}


def docker_hub():
    return {"totals": {"docker_hub": get(f"https://hub.docker.com/v2/repositories/{REPO}/")["pull_count"]}}


def open_vsx():
    return {"totals": {"open_vsx": get(f"https://open-vsx.org/api/{REPO}")["downloadCount"]}}


def vscode():
    answer = get(
        "https://marketplace.visualstudio.com/_apis/public/gallery/extensionquery",
        {"filters": [{"criteria": [{"filterType": 7, "value": REPO.replace("/", ".")}]}], "flags": 914},
        {"Accept": "application/json;api-version=7.2-preview.1"},
    )
    statistics = {s["statisticName"]: s["value"] for s in answer["results"][0]["extensions"][0]["statistics"]}
    return {"totals": {"vscode": int(statistics.get("install", 0) + statistics.get("downloadCount", 0))}}


def collect(today):
    """Every source's numbers. One that doesn't answer is left out and named."""
    totals, daily, failed = {}, {}, []
    for name, source in (
        ("GitHub", github), ("npm", lambda: npm(today)), ("PyPI", pypi), ("NuGet", nuget),
        ("Docker Hub", docker_hub), ("Open VSX", open_vsx), ("VS Code Marketplace", vscode),
    ):
        try:
            found = source()
            totals.update(found.get("totals", {}))
            daily.update(found.get("daily", {}))
        except Exception as error:
            print(f"::warning::{name} didn't answer: {error}")
            failed.append(name)
    return totals, daily, failed


def report(history, daily, today, failed):
    """The digest's table: the last day, the last 7 days and the total of each source, and of all.

    A source that only has a total is compared with the totals recorded a day and a week ago; a
    dash means there's nothing to compare with yet, and the last row leaves it out.
    """
    now = history.get(str(today), {})

    def since(key, days):
        then = history.get(str(today - dt.timedelta(days=days)), {}).get(key)
        return now[key] - then if key in now and then is not None else "-"

    rows = []
    for key, name in SOURCES:
        if key in daily:
            days = [daily[key].get(str(today - dt.timedelta(days=n))) for n in range(1, 8)]
            known = [d for d in days if d is not None]
            last, week = days[0] if days[0] is not None else "-", sum(known) if known else "-"
        else:
            last, week = since(key, 1), since(key, 7)
        rows.append([name, last, week, now.get(key, "-")])
    known = [[n for n in column if n != "-"] for column in list(zip(*rows))[1:]]
    note = f"Counted {today} (UTC) by each registry. They include mirrors, scanners and CI, most of all on release days."
    if any(len(numbers) < len(rows) for numbers in known):
        note += " The last row adds up the numbers shown; places with a dash aren't in it."
    rows.append(["All places", *(sum(numbers) if numbers else "-" for numbers in known)])
    if failed:
        note += f" No answer from {', '.join(failed)}."
    return {"title": "HexDB downloads", "columns": ["Where", "Last day", "Last 7 days", "Total"], "rows": rows, "note": note}


def main(folder):
    today = dt.datetime.now(dt.timezone.utc).date()
    path = pathlib.Path(folder) / "downloads.json"
    history = json.loads(path.read_text("utf-8")) if path.exists() else {}
    totals, daily, failed = collect(today)
    if not totals and not daily:
        sys.exit("No source answered; nothing recorded.")
    # Run again on the same day, a source that fails now keeps what it said before.
    history[str(today)] = {**history.get(str(today), {}), **totals}
    oldest = str(today - dt.timedelta(days=KEEP_DAYS))
    history = {day: counts for day, counts in sorted(history.items()) if day > oldest}
    path.write_text(json.dumps(history, indent=1) + "\n", "utf-8")
    table = report(history, daily, today, failed)
    (pathlib.Path(folder) / "report.json").write_text(json.dumps(table, indent=1) + "\n", "utf-8")
    for row in [table["columns"], *table["rows"]]:
        print("{:<36}{:>10}{:>13}{:>10}".format(*map(str, row)))


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
