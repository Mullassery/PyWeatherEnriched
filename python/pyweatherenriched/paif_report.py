"""Weather enrichment as PAIF: what was enriched, what was not, and why.

PAIF is the finding format of the Data Pipeline Reliability & Quality family.
Enrichment fails row by row (an unknown place, a timestamp the archive does
not hold yet, the service down) and the failed rows get empty weather columns,
so a downstream model trains on gaps nobody saw. This module turns those
gaps into findings and counts.

Locations can be home addresses, so they never go into the report: findings
carry row numbers and the kind of failure, not the place or the raw message.

* Resource ``dataset:<NAME>`` with ``--dataset`` (the table being enriched,
  so findings meet other tools' on the same id), else ``file:<input name>``.
* Counts: ``input``, ``output`` and ``rejected`` (rows without weather).
* Checks: ``nullability`` (every row got weather), ``counts`` (as many rows
  out as in), ``freshness`` (no timestamp newer than the archive holds).
* Findings: ``WEATHER.LOCATION.UNRESOLVED``, ``WEATHER.TIMESTAMP.INVALID``,
  ``WEATHER.TIMESTAMP.FUTURE``, ``WEATHER.DATA.NOT_YET_AVAILABLE``,
  ``WEATHER.DATA.MISSING``, ``WEATHER.SOURCE.UNREACHABLE``,
  ``WEATHER.ENRICH.FAILED`` and ``WEATHER.ENRICH.FAILURE_RATE``.
"""

from __future__ import annotations

import datetime as _dt
import os
import re
from typing import Any, Dict, List, Optional, Sequence

from . import _paif

TOOL = "PyWeatherEnriched"
# Open-Meteo's archive is published with a delay of a few days.
ARCHIVE_LAG = _dt.timedelta(days=5)
_SAMPLE = 10

# (rule, severity, category, pattern, message, recommendation)
_KINDS = [
    ("WEATHER.TIMESTAMP.INVALID", "medium", "data_quality", r"could not parse timestamp",
     "timestamp(s) could not be parsed",
     "Use ISO 8601 timestamps (2024-06-01T12:00:00) or YYYY-MM-DD dates."),
    ("WEATHER.LOCATION.UNRESOLVED", "medium", "data_quality",
     r"no geocoding results|invalid (latitude|longitude) in geocoding",
     "location(s) could not be geocoded",
     "Make the locations more specific (city, region, country), or pass coordinates."),
    ("WEATHER.SOURCE.UNREACHABLE", "high", "execution",
     r"request failed|returned status|failed to parse (geocoding|weather) response",
     "lookup(s) failed because a weather or geocoding service was unreachable or errored",
     "Retry later; check network access to nominatim.openstreetmap.org and "
     "archive-api.open-meteo.com, and the services' rate limits."),
    ("WEATHER.DATA.MISSING", "medium", "data_quality",
     r"no weather data returned|missing (temperature|humidity)|no weather returned",
     "row(s) got no weather observation for their place and time",
     "The archive has no observation there; check the timestamps' range and time zone."),
]


def _version() -> str:
    try:
        from importlib.metadata import version

        return version("pyweatherenriched")
    except Exception:  # pragma: no cover - uninstalled checkout
        return "0.0.0+unknown"


def new_document(command: Sequence[str], input_path: str) -> _paif.PaifDocument:
    return _paif.PaifDocument(
        TOOL,
        _version(),
        command=command,
        inputs=[input_path],
        scope=_paif.scope_from(mode="snapshot", key="weather:" + os.path.abspath(input_path)),
    )


def resource_id(input_path: str, dataset: Optional[str]) -> str:
    return f"dataset:{dataset}" if dataset else f"file:{os.path.basename(input_path)}"


def parse_time(value: Any) -> Optional[_dt.datetime]:
    """The row's timestamp as naive UTC, or None when it cannot be read."""
    if value is None:
        return None
    text = str(value).strip()
    if not text or text.lower() in ("nan", "nat", "none"):
        return None
    try:
        parsed = _dt.datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is not None:
        parsed = parsed.astimezone(_dt.timezone.utc).replace(tzinfo=None)
    return parsed


def classify(error: str) -> str:
    for rule, _sev, _cat, pattern, _msg, _rec in _KINDS:
        if re.search(pattern, error, re.IGNORECASE):
            return rule
    return "WEATHER.ENRICH.FAILED"


def add_run(
    doc: _paif.PaifDocument,
    *,
    input_path: str,
    timestamps: Sequence[Any],
    output_rows: int,
    errors: List[Dict[str, Any]],
    dataset: Optional[str] = None,
    max_failure_rate: float = 0.05,
    now: Optional[_dt.datetime] = None,
) -> None:
    """Record one enrichment run. ``errors`` is ``[{"row": i, "error": str}]``
    (0-based positions), as ``enrich_dataframe`` leaves in ``attrs``."""
    now = now or _dt.datetime.now(_dt.timezone.utc).replace(tzinfo=None)
    rid = resource_id(input_path, dataset)
    total = len(timestamps)
    related = [{"id": f"file:{os.path.basename(input_path)}", "relation": "same_as"}] if dataset else []

    def add(rule: str, severity: str, category: str, message: str, rows: List[int],
            recommendation: str, **evidence: Any) -> None:
        doc.add(rule, severity, category, rid, message,
                evidence={"count": len(rows), "rows": rows[:_SAMPLE], **evidence},
                recommendation=recommendation, related=related)

    # Timestamps first: they explain most failures before any lookup.
    times = [parse_time(t) for t in timestamps]
    future = [i + 2 for i, t in enumerate(times) if t is not None and t > now]
    recent = [i + 2 for i, t in enumerate(times) if t is not None and now - ARCHIVE_LAG < t <= now]
    if future:
        add("WEATHER.TIMESTAMP.FUTURE", "high", "data_quality",
            f"{len(future)} row(s) have a timestamp in the future; there is no observed weather for them.",
            future, "Check the timestamps' time zone and the clock of the system that wrote them.")
    if recent:
        add("WEATHER.DATA.NOT_YET_AVAILABLE", "medium", "freshness",
            f"{len(recent)} row(s) are newer than the weather archive (it lags about "
            f"{ARCHIVE_LAG.days} days); they cannot be enriched yet.",
            recent, "Enrich these rows again in a few days, or use a forecast source for them.",
            archive_lag_days=ARCHIVE_LAG.days)
    doc.check("freshness", rid, not future and not recent,
              f"{len(future) + len(recent)} row(s) newer than the archive")
    known = [t for t in times if t is not None and t <= now]
    if known:
        # The newest row enriched; no SLA: how old input may be is the pipeline's call.
        doc.fresh(rid, max(known), observed_at=now)

    explained = set(future) | set(recent)
    grouped: Dict[str, List[int]] = {}
    for err in errors:
        row = int(err["row"]) + 2  # 1-based, after the header line
        if row in explained:
            continue
        grouped.setdefault(classify(str(err.get("error", ""))), []).append(row)
    details = {k[0]: k for k in _KINDS}
    for rule, rows in sorted(grouped.items()):
        if rule in details:
            _r, severity, category, _p, what, recommendation = details[rule]
        else:
            severity, category, what = "medium", "execution", "row(s) could not be enriched"
            recommendation = "Run the rows again with logging on to see the underlying error."
        add(rule, severity, category, f"{len(rows)} {what}.", sorted(rows), recommendation)

    failed = len(errors)
    doc.count(rid, total, "input")
    doc.count(rid, output_rows, "output")
    doc.count(rid, failed, "rejected")
    doc.check("nullability", rid, failed == 0, f"{failed} of {total} row(s) have no weather")
    doc.check("counts", rid, output_rows == total, f"{output_rows} row(s) written, {total} read")
    rate = failed / total if total else 0.0
    if total and rate > max_failure_rate:
        doc.add("WEATHER.ENRICH.FAILURE_RATE", "high", "data_quality", rid,
                f"{failed} of {total} row(s) ({rate:.1%}) have no weather, above the "
                f"{max_failure_rate:.1%} allowed.",
                evidence={"failed": failed, "total": total, "rate": round(rate, 4),
                          "max_failure_rate": max_failure_rate},
                recommendation="Fix the causes in the other WEATHER findings before using the output.",
                related=related)


def exit_code(doc: _paif.PaifDocument, fail_on: str) -> int:
    if fail_on == "never" or doc.worst is None:
        return 0
    return int(_paif.SEVERITIES.index(doc.worst) <= _paif.SEVERITIES.index(fail_on))
