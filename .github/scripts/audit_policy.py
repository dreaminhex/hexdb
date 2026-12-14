"""Make Cargo exception ownership and review dates explicit."""
import datetime as dt
from pathlib import Path
import tomllib

def validate(config, policy, today):
    ignored = set(config.get("advisories", {}).get("ignore", []))
    rows = policy.get("exception", {})
    if ignored != set(rows):
        raise ValueError("Compare .cargo/audit.toml with .github/audit-reviews.toml")
    for ident, row in rows.items():
        if not row["owner"].strip() or not row["reason"].strip():
            raise ValueError("Missing review context for " + ident)
        if row["review_by"] <= today:
            raise ValueError("Reassess or remove " + ident)
    print(f"{len(ignored)} RustSec exceptions have recorded, current review dates")

if __name__ == "__main__":
    validate(tomllib.loads(Path(".cargo/audit.toml").read_text()),
             tomllib.loads(Path(".github/audit-reviews.toml").read_text()),
             dt.datetime.now(dt.timezone.utc).date())
