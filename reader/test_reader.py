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
