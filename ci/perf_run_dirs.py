"""Allocate and select retained performance campaign directories."""

from pathlib import Path
import re
import uuid


def select_campaign_dir(base: Path, *, resume: bool, resume_id: str | None) -> Path:
    """Allocate a new campaign or select one explicit, existing campaign."""
    if not resume:
        if resume_id:
            raise ValueError("ZCCACHE_PERF_RESUME_ID requires --resume")
        campaign = base / uuid.uuid4().hex
        campaign.mkdir(parents=True, exist_ok=False)
        return campaign
    if resume_id:
        if resume_id == "legacy":
            candidates = [base]
        elif re.fullmatch(r"[0-9a-f]{32}", resume_id):
            candidates = [base / resume_id]
        else:
            raise ValueError("ZCCACHE_PERF_RESUME_ID must be a 32-character run ID or legacy")
    else:
        candidates = [base] if (base / "campaign-identity.json").is_file() else []
        if base.is_dir():
            candidates += [child for child in base.iterdir() if child.is_dir() and (child / "campaign-identity.json").is_file()]
    if len(candidates) != 1 or not (candidates[0] / "campaign-identity.json").is_file():
        raise ValueError("select one existing campaign with ZCCACHE_PERF_RESUME_ID")
    return candidates[0]
