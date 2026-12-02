"""Check results and how they roll up into one status per acceptance test."""

from __future__ import annotations

# pass / fail / partial / unsupported come from the spec (§6); not_run marks harness gaps and
# info marks report-only items, so neither can be mistaken for a property of the system
STATUSES = ("pass", "fail", "partial", "unsupported", "not_run", "info", "error")


def check(status: str, **fields) -> dict:
    if status not in STATUSES:
        raise ValueError(status)
    return {"status": status, **fields}


def overall(checks: dict[str, dict]) -> str:
    ran = [c["status"] for c in checks.values() if c["status"] not in ("not_run", "info")]
    if "fail" in ran:
        return "fail"
    if not ran:
        return "not_run"
    if all(s == "unsupported" for s in ran):
        return "unsupported"
    if any(s in ("unsupported", "partial") for s in ran):
        return "partial"
    return "pass"


def block(checks: dict[str, dict], **extra) -> dict:
    return {
        "status": overall(checks),
        "checks": checks,
        "unsupported": [k for k, c in checks.items() if c["status"] == "unsupported"],
        "not_run": [k for k, c in checks.items() if c["status"] == "not_run"],
        **extra,
    }
