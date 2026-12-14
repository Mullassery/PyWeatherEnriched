"""``pyweatherenriched enrich --paif``: enrichment gaps as PAIF 1.0 (no network)."""

from __future__ import annotations

import datetime as dt
import json
from pathlib import Path

import pandas as pd
import pytest

from pyweatherenriched import _paif, paif_report
from pyweatherenriched.cli import main
from pyweatherenriched.features import enrich_dataframe

SCHEMA = json.loads((Path(__file__).parent / "paif-1.0.schema.json").read_text())


def _validate(doc: dict) -> None:
    jsonschema = pytest.importorskip("jsonschema")
    jsonschema.validate(doc, SCHEMA)


class StubEnricher:
    """Answers like the Rust core's enrich_batch, failing the way it does."""

    failures = {
        "Nowhere": "no geocoding results for location \"Nowhere\"",
        "Down": "weather request failed for \"Down\": request failed after 4 attempts: timeout",
        "Gap": "no weather data returned for \"Gap\" at \"2024-06-01\"",
    }

    def enrich_batch(self, rows):
        out = []
        for location, timestamp in rows:
            if location in self.failures:
                out.append({"location": location, "timestamp": timestamp,
                            "error": self.failures[location]})
            elif paif_report.parse_time(timestamp) is None:
                out.append({"location": location, "timestamp": timestamp,
                            "error": f"could not parse timestamp {timestamp!r}"})
            else:
                out.append({"location": location, "latitude": 1.0, "longitude": 2.0,
                            "temperature": 20.0, "humidity": 50.0, "condition": "Clear",
                            "timestamp": timestamp})
        return out


def _csv(tmp_path, rows):
    path = tmp_path / "deliveries.csv"
    pd.DataFrame(rows, columns=["id", "location", "timestamp"]).to_csv(path, index=False)
    return path


def test_failures_are_classified_without_leaking_locations(tmp_path, capsys):
    now = dt.datetime.now(dt.timezone.utc).replace(tzinfo=None)
    future = (now + dt.timedelta(days=30)).isoformat(timespec="seconds")
    recent = (now - dt.timedelta(days=1)).isoformat(timespec="seconds")
    path = _csv(tmp_path, [
        ["1", "Chicago", "2024-06-01T12:00:00"],
        ["2", "Nowhere", "2024-06-01T12:00:00"],
        ["3", "Down", "2024-06-01T12:00:00"],
        ["4", "Gap", "2024-06-01T12:00:00"],
        ["5", "Miami", "soon"],
        ["6", "Gap", future],
        ["7", "Gap", recent],
    ])
    code = main(["enrich", str(path), "--out", str(tmp_path / "out.csv"), "--paif", "-",
                 "--dataset", "raw_deliveries"], enricher=StubEnricher())
    captured = capsys.readouterr()
    doc = json.loads(captured.out)
    _validate(doc)
    assert code == 1
    rows = {f["rule_id"]: f["evidence"].get("rows") for f in doc["findings"]}
    assert rows["WEATHER.LOCATION.UNRESOLVED"] == [3]
    assert rows["WEATHER.SOURCE.UNREACHABLE"] == [4]
    assert rows["WEATHER.DATA.MISSING"] == [5]
    assert rows["WEATHER.TIMESTAMP.INVALID"] == [6]
    assert rows["WEATHER.TIMESTAMP.FUTURE"] == [7]
    assert rows["WEATHER.DATA.NOT_YET_AVAILABLE"] == [8]
    assert "WEATHER.ENRICH.FAILURE_RATE" in rows
    text = json.dumps(doc)
    for place in ("Nowhere", "Chicago", "Miami", "Down"):
        assert place not in text
    assert {c["stage"]: c["count"] for c in doc["counts"]} == {"input": 7, "output": 7, "rejected": 6}
    assert all(f["resource"]["id"] == "dataset:raw_deliveries" for f in doc["findings"])
    assert "enriched 1 of 7" in captured.err
    assert pd.read_csv(tmp_path / "out.csv")["temperature"].notna().sum() == 1


def test_clean_run_passes(tmp_path, capsys):
    path = _csv(tmp_path, [["1", "Chicago", "2024-06-01T12:00:00"]])
    out_paif = tmp_path / "w.paif.json"
    assert main(["enrich", str(path), "--out", str(tmp_path / "o.csv"), "--paif", str(out_paif)],
                enricher=StubEnricher()) == 0
    doc = json.loads(out_paif.read_text())
    _validate(doc)
    assert doc["findings"] == [] and all(c["passed"] for c in doc["checks"])
    assert doc["freshness"][0]["last_updated"].startswith("2024-06-01T12:00:00")


def test_bad_input_exits_2(tmp_path, capsys):
    stub = StubEnricher()
    assert main(["enrich", str(tmp_path / "none.csv"), "--out", "x.csv"], enricher=stub) == 2
    path = tmp_path / "other.csv"
    path.write_text("place,when\nChicago,2024-01-01\n")
    assert main(["enrich", str(path), "--out", str(tmp_path / "o.csv")], enricher=stub) == 2
    assert "--location-col" in capsys.readouterr().err
    good = _csv(tmp_path, [["1", "Chicago", "2024-06-01"]])
    assert main(["enrich", str(good), "--out", str(tmp_path / "o.csv"), "--dataset", "t"],
                enricher=stub) == 2
    assert main(["enrich", str(good), "--out", str(tmp_path / "o.csv"), "--paif", "-",
                 "--max-failure-rate", "2"], enricher=stub) == 2


def test_enrich_dataframe_reports_failures_in_attrs():
    df = pd.DataFrame({"location": ["Chicago", "Nowhere"], "timestamp": ["2024-06-01", "2024-06-01"]})
    out = enrich_dataframe(StubEnricher(), df)
    assert out.attrs["enrichment_errors"] == [
        {"row": 1, "error": StubEnricher.failures["Nowhere"]}
    ]


def test_unknown_errors_still_count():
    doc = _paif.PaifDocument("PyWeatherEnriched", "test")
    paif_report.add_run(doc, input_path="in.csv", timestamps=["2024-01-01"], output_rows=1,
                        errors=[{"row": 0, "error": "something new"}], max_failure_rate=1.0)
    _validate(doc.to_dict())
    assert [f["rule_id"] for f in doc.findings] == ["WEATHER.ENRICH.FAILED"]
