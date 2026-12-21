"""Integration checks against fictional saves, never private career data."""
import hashlib
import json
import subprocess
import sys
from pathlib import Path

import pytest
from fmsave._container import read_index, read_section
from main import detect_version, read_save

ROOT = Path(__file__).resolve().parent.parent

@pytest.mark.parametrize("edition", [26, 27])
def test_reads_edition_and_preserves_save(edition):
    path = ROOT / f"tests/fixtures/fm{edition}-synthetic.fm"
    before = hashlib.sha256(path.read_bytes()).digest()
    assert detect_version(path) == edition
    result = read_save(path, edition)
    assert result["fm_version"] == edition
    assert result["players"][0]["name"] == "Alex Example"
    assert result["players"][0]["ca"] == (140 if edition == 26 else 120)
    assert result["players"][0]["pa"] == (165 if edition == 26 else 150)
    assert result["players"][0]["attributes"]["Cro"] > 0
    assert all(p["contract_listing_flags"] is None for p in result["players"])
    assert before == hashlib.sha256(path.read_bytes()).digest()


def test_fixture_evidence_fields_and_unknowns():
    fm26 = read_save(ROOT / "tests/fixtures/fm26-synthetic.fm", 26)
    by_uid = {p["uid"]: p for p in fm26["players"]}
    alex = by_uid[900002]
    assert alex["home_grown_club_uids"] == [5002]
    assert alex["home_grown_nation_ids"] == [5]
    assert alex["transfer_value_raw"] == 4500000
    assert alex["transfer_value_state"] == "ok"
    assert alex["best_position"] == "DC"
    assert alex["uid_is_save_local"] is False

    for uid, expected_state in [(900003, "unset"), (900004, "placeholder"), (900015, "zero")]:
        player = by_uid[uid]
        assert player["home_grown_club_uids"] == []
        assert player["home_grown_nation_ids"] == []
        assert player["transfer_value_raw"] is None
        assert player["transfer_value_state"] == expected_state
        assert player["best_position"] == "DC"
        assert player["uid_is_save_local"] is False

    fm27 = read_save(ROOT / "tests/fixtures/fm27-synthetic.fm", 27)
    assert len(fm27["players"]) == 1
    p27 = fm27["players"][0]
    assert p27["uid"] == 900101
    assert p27["home_grown_club_uids"] == []
    assert p27["home_grown_nation_ids"] == []
    assert p27["transfer_value_raw"] == 500000
    assert p27["transfer_value_state"] == "ok"
    assert p27["best_position"] == "DC"
    assert p27["uid_is_save_local"] is False


def test_player_row_clauses_training_best_position_and_uid_provenance():
    from dataclasses import make_dataclass
    from types import SimpleNamespace
    from main import ANNUAL_USD, ATTR_NAMES, player_row

    pos_fields = ("gk", "sw", "dl", "dc", "dr", "dm", "ml", "mc", "mr", "aml", "amc", "amr", "stc", "wbl", "wbr")
    Positions = make_dataclass("Positions", [(k, int) for k in pos_fields])

    def make_player(**overrides):
        attrs = SimpleNamespace(**{f: 10 for f in ATTR_NAMES if f not in ("left_foot", "right_foot")})
        pos_defaults = {k: 1 for k in pos_fields}
        pos_defaults.update(overrides.pop("positions", {}))
        base = dict(
            uid=123, unique_id=456, name="Test Player", age=22, birth_date=None,
            nation_id=1, club_short_name="Test FC", club_name="Test Football Club",
            ability=SimpleNamespace(current=130, potential=155),
            reputation=SimpleNamespace(bucket=5000),
            height_cm=180, attributes=attrs, positions=Positions(**pos_defaults),
            personality=None, left_foot=10, right_foot=15, contract=None,
            home_grown_club_uids=None, home_grown_nation_ids=None,
            transfer_value=None, transfer_value_state=None,
        )
        base.update(overrides)
        return SimpleNamespace(**base)

    recognized = SimpleNamespace(kind=SimpleNamespace(raw=0), value=100000, parameter=None)
    foreign = SimpleNamespace(kind=SimpleNamespace(raw=16), value=50000, parameter=7)
    unknown = SimpleNamespace(kind=SimpleNamespace(raw=99), value=10000, parameter=None)
    no_value = SimpleNamespace(kind=SimpleNamespace(raw=18), value=None, parameter=None)
    contract = SimpleNamespace(
        kind=SimpleNamespace(raw=1), wage=1000, end=None,
        clauses=(recognized, foreign, unknown, no_value),
    )

    row = player_row(
        make_player(
            contract=contract,
            positions={"dl": 18, "dm": 18, "dc": 15},
            home_grown_club_uids=(5002, None, 0, -3, True, 5009),
            home_grown_nation_ids=(5, 0, -1),
            transfer_value=1234567,
            transfer_value_state=SimpleNamespace(value="ok"),
        ),
        26,
        {1: "Nation #1"},
    )
    assert row["release_clauses"] == [
        {"kind": 0, "condition": "Minimum fee", "amount_usd": round(100000 * ANNUAL_USD[26] / 52), "parameter": None},
        {"kind": 16, "condition": "Foreign clubs", "amount_usd": round(50000 * ANNUAL_USD[26] / 52), "parameter": 7},
    ]
    assert row["home_grown_club_uids"] == [5002, 5009]
    assert row["home_grown_nation_ids"] == [5]
    assert row["transfer_value_raw"] == 1234567
    assert row["transfer_value_state"] == "ok"
    assert row["best_position"] == "DL"
    assert row["uid"] == 456
    assert row["uid_is_save_local"] is False

    fallback = player_row(make_player(unique_id=None, positions={"gk": 1, "stc": 1}), 26, {})
    assert fallback["uid"] == 123
    assert fallback["uid_is_save_local"] is True
    assert fallback["best_position"] == "?"
    assert fallback["home_grown_club_uids"] is None
    assert fallback["home_grown_nation_ids"] is None
    assert fallback["transfer_value_raw"] is None
    assert fallback["transfer_value_state"] is None
    assert fallback["release_clauses"] is None

    no_clauses = player_row(
        make_player(contract=SimpleNamespace(kind=SimpleNamespace(raw=1), wage=None, end=None, clauses=None)),
        27,
        {},
    )
    assert no_clauses["release_clauses"] is None

    missing_player = make_player()
    delattr(missing_player, "home_grown_club_uids")
    delattr(missing_player, "home_grown_nation_ids")
    delattr(missing_player, "transfer_value")
    delattr(missing_player, "transfer_value_state")
    missing_row = player_row(missing_player, 26, {})
    assert missing_row["home_grown_club_uids"] is None
    assert missing_row["home_grown_nation_ids"] is None
    assert missing_row["transfer_value_raw"] is None
    assert missing_row["transfer_value_state"] is None


def test_detection_ignores_filename(tmp_path):
    misleading = tmp_path / "FM24 career.fm"
    misleading.write_bytes((ROOT / "tests/fixtures/fm27-synthetic.fm").read_bytes())
    assert detect_version(misleading) == 27


def test_malformed_save_and_unsupported_edition_fail(tmp_path):
    broken = tmp_path / "broken.fm"
    broken.write_bytes(b"not a save")
    with pytest.raises(Exception):
        detect_version(broken)
    path = ROOT / "tests/fixtures/fm27-synthetic.fm"
    index = read_index(path)
    summary = read_section(index, "save_game_summary")
    assert b"27.0.0+2486695" in summary
    from unittest.mock import patch
    with patch("main.read_section", return_value=summary.replace(b"27.0.0+2486695", b"25.0.0+2486695")):
        with pytest.raises(ValueError, match="FM25"):
            detect_version(path)


def test_reader_cli_produces_json_and_errors_do_not_overwrite_save(tmp_path):
    path = ROOT / "tests/fixtures/fm26-synthetic.fm"
    output = tmp_path / "output.json"
    result = subprocess.run([sys.executable, str(ROOT / "reader/main.py"), str(path), str(output)], capture_output=True)
    assert result.returncode == 0, result.stderr
    assert json.loads(output.read_text())["fm_version"] == 26
    before = path.read_bytes()
    result = subprocess.run([sys.executable, str(ROOT / "reader/main.py"), str(path), str(path)], capture_output=True)
    assert result.returncode != 0
    assert path.read_bytes() == before


def test_managed_club_uses_identity_not_names_and_unknown_stays_unknown():
    result = read_save(ROOT / "tests/fixtures/fm26-synthetic.fm", 26)
    assert result["managed_club"]["name"] == "Northbridge"
    assert any(p["my_club"] is True for p in result["players"])
    assert any(p["my_club"] is False for p in result["players"])
    result = read_save(ROOT / "tests/fixtures/fm27-synthetic.fm", 27)
    assert result["managed_club"] is None
    assert all(p["my_club"] is None for p in result["players"])


def test_multiple_humans_never_select_an_arbitrary_manager():
    from unittest.mock import patch
    from main import managed_context
    with patch("main.human_count", return_value=2):
        assert managed_context(None, ROOT / "tests/fixtures/fm26-synthetic.fm") is None


@pytest.mark.parametrize("encoding, club", [("cp1252", "Lübeck"), ("cp1252", "東京"), ("gbk", "北京")])
def test_fm24_context_is_utf8_on_windows_pipes(monkeypatch, encoding, club):
    import io
    import main

    context = {"human_count": 1, "clubs": [{"name": club, "manager_name": "José"}]}
    pipe = io.BytesIO()
    stdout = io.TextIOWrapper(pipe, encoding=encoding, write_through=True)
    monkeypatch.setattr(sys, "stdout", stdout)
    monkeypatch.setattr(sys, "argv", ["foxy-reader", "career.fm", "--fm24-context"])
    monkeypatch.setattr(main, "detect_version", lambda path: 24)
    monkeypatch.setattr(main, "fm24_context", lambda path: context)
    main.main()
    assert json.loads(pipe.getvalue().decode("utf-8")) == context
