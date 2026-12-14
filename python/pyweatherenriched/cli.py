"""``pyweatherenriched enrich``: add observed weather to a CSV, report the gaps.

Exit codes: 0 ok, 1 a PAIF finding at ``--fail-on`` or worse, 2 bad input.
"""

from __future__ import annotations

import argparse
import sys
from typing import Any, Optional, Sequence

from pyweatherenriched import _family


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="pyweatherenriched",
        description="Hyperlocal weather enrichment for operational data.",
    )
    sub = parser.add_subparsers(dest="command", required=True)
    enrich = sub.add_parser(
        "enrich",
        help="Add observed weather to each row of a CSV",
        description=(
            "Geocode each row's location and add the observed temperature, humidity and "
            "condition at its timestamp (Nominatim + Open-Meteo archive; needs network). "
            "Rows that cannot be enriched keep empty weather columns and are reported."
        ),
    )
    enrich.add_argument("input", help="CSV with a location and a timestamp column")
    enrich.add_argument("--out", required=True, help="Where to write the enriched CSV")
    enrich.add_argument("--location-col", default="location")
    enrich.add_argument("--timestamp-col", default="timestamp")
    enrich.add_argument("--cache-size", type=int, default=1000)
    paif = enrich.add_argument_group(
        "PAIF (the Data Pipeline Reliability & Quality family's finding format)"
    )
    paif.add_argument("--paif", metavar="PATH", help="Write PAIF 1.0 findings ('-' for stdout)")
    paif.add_argument(
        "--dataset",
        help="The table being enriched, e.g. raw_deliveries; findings use dataset:NAME",
    )
    paif.add_argument(
        "--max-failure-rate",
        type=float,
        default=0.05,
        help="With --paif: report WEATHER.ENRICH.FAILURE_RATE (high) above this share "
        "of rows without weather (default 0.05)",
    )
    paif.add_argument(
        "--fail-on",
        choices=["critical", "high", "medium", "low", "info", "never"],
        default="high",
        help="With --paif: exit 1 when a finding is at least this severe (default: high)",
    )
    family_parser = sub.add_parser("family", help=_family.HELP)
    _family.configure_parser(family_parser)

    return parser


def _error(message: str) -> int:
    print(f"error: {message}", file=sys.stderr)
    return 2


def main(argv: Optional[Sequence[str]] = None, enricher: Any = None) -> int:
    args = _parser().parse_args(argv)
    if args.command == "family":
        return _family.run_args(args, "PyWeatherEnriched")
    if not 0.0 <= args.max_failure_rate <= 1.0:
        return _error(f"--max-failure-rate must be between 0 and 1, got {args.max_failure_rate}")
    if not args.paif and (
        args.dataset or args.max_failure_rate != 0.05 or args.fail_on != "high"
    ):
        return _error("--dataset, --max-failure-rate and --fail-on only apply with --paif")
    if args.cache_size < 1:
        return _error("--cache-size must be at least 1")

    import pandas as pd

    from pyweatherenriched.features import enrich_dataframe

    try:
        df = pd.read_csv(args.input, dtype=str, keep_default_na=False)
    except FileNotFoundError:
        return _error(f"{args.input}: no such file")
    except Exception as exc:  # pandas raises several parser errors
        return _error(f"{args.input}: not a readable CSV ({exc})")
    for column, flag in ((args.location_col, "--location-col"), (args.timestamp_col, "--timestamp-col")):
        if column not in df.columns:
            return _error(
                f"{args.input} has no column {column!r} (set {flag}); columns: {list(df.columns)}"
            )

    if enricher is None:
        from pyweatherenriched import WeatherEnricher

        enricher = WeatherEnricher(cache_size=args.cache_size)

    from pyweatherenriched import _paif, paif_report

    doc = paif_report.new_document(["pyweatherenriched", *(argv or sys.argv[1:])], args.input)
    with _paif.otel_span("pyweatherenriched.enrich", doc):
        out = enrich_dataframe(enricher, df, args.location_col, args.timestamp_col)
        try:
            out.to_csv(args.out, index=False)
        except OSError as exc:
            return _error(f"cannot write {args.out}: {exc}")
        errors = out.attrs.get("enrichment_errors", [])
        paif_report.add_run(
            doc,
            input_path=args.input,
            timestamps=list(df[args.timestamp_col]),
            output_rows=len(out),
            errors=errors,
            dataset=args.dataset,
            max_failure_rate=args.max_failure_rate,
        )
    print(
        f"enriched {len(out) - len(errors)} of {len(out)} row(s) -> {args.out}"
        + (f"; {len(errors)} without weather" if errors else ""),
        file=sys.stderr,
    )
    if not args.paif:
        return 0
    try:
        doc.write(None if args.paif == "-" else args.paif)
    except OSError as exc:
        return _error(str(exc))
    return paif_report.exit_code(doc, args.fail_on)


if __name__ == "__main__":
    sys.exit(main())
