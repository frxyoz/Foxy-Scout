"""Packaged, read-only FM26/27 reader. FM24 continues through the Rust reader."""
from __future__ import annotations

import argparse
import json
import re
import struct
import sys
import warnings
from dataclasses import asdict
from pathlib import Path

import fmsave
from fmsave._container import ContainerLimits, read_index, read_section

# Keep the normalized USD convention used by Foxy Scout's existing save records.
ANNUAL_USD = {26: 70.2286, 27: 70.0777}
ATTR_NAMES = "crossing dribbling finishing heading long_shots marking off_the_ball passing penalty_taking tackling vision handling aerial_reach command_of_area communication kicking throwing anticipation decisions one_on_ones positioning reflexes first_touch technique left_foot right_foot flair corners teamwork work_rate long_throws eccentricity rushing_out punching acceleration free_kick_taking strength stamina pace jumping_reach leadership dirtiness balance bravery consistency aggression agility important_matches injury_proneness versatility natural_fitness determination composure concentration".split()
ATTR_KEYS = "Cro Dri Fin Hea LS Mar OTB Pas PT Tac Vis Han AA CoA Comm Kic Thr Ant Dec 1v1 Pos Ref FT Tec LF RF Fla Cor TW WR LT Ecc RO TTP Acc FK Str Sta Pac JR Lea Dirt Bal Bra Consis Agg Agi ImpM InjP Vers NF Det Com Con".split()
PERSONALITY = dict(zip("Adapt Ambi Loyal Press Prof Sport Contr Tempr".split(), "adaptability ambition loyalty pressure professionalism sportsmanship controversy temperament".split()))
STAFF_ATTRS = {
    "GK Shot Stopping": "goalkeeping", "Judging Player Ability": "judging_player_ability",
    "Judging Player Potential": "judging_player_potential", "Man Management": "people_management",
    "Motivating": "motivating", "Physiotherapy": "physiotherapy", "Tactical Knowledge": "tactical_knowledge",
    "Attacking": "attacking", "Defending": "defending", "Fitness": "fitness", "Possession": "possession",
    "Technical": "technical", "Tactical": "tactical", "Analysing Data": "analysing_data",
    "Sports Science": "sports_science", "Negotiating": "negotiating", "Judging Staff Ability": "judging_staff_ability",
    "Set Pieces": "set_pieces", "Level of Discipline": "authority", "Working With Youngsters": "working_with_youngsters",
    "Determination": "determination", "Adaptability": "adaptability",
}
ROLE_NAMES = {"head_of_youth_development": "Head of Youth Development", "director_of_football": "Director of Football"}
CLAUSES = {0: "Minimum fee", 1: "Relegation", 2: "Non-promotion", 16: "Foreign clubs", 17: "Domestic higher division", 18: "Domestic clubs"}
# Keep FM24's exact tie-breaking order from src-tauri/src/parser.rs::POSITIONS.
POSITIONS = ("GK", "SW", "DL", "DC", "DR", "DM", "ML", "MC", "MR", "AML", "AMC", "AMR", "ST", "WBL", "WBR")


def detect_version(path: Path) -> int:
    # Use the edition that last saved the file, not its filename, directory or the
    # original database version (careers can be imported into a newer edition).
    index = read_index(path, limits=ContainerLimits(frame_decompressed_cap=500 * 1024**2, total_decompressed_cap=2 * 1024**3))
    summary = read_section(index, "save_game_summary")
    versions = set()
    for match in re.finditer(rb"(?<![0-9])([0-9]{2})\.[0-9]+\.[0-9]+(?:\+[0-9]+)?(?![0-9+])", summary):
        at = match.start()
        if at >= 4 and struct.unpack_from("<I", summary, at - 4)[0] == len(match[0]):
            versions.add(int(match[1]))
    if len(versions) != 1:
        raise ValueError("Cannot identify the Football Manager edition in this save.")
    version = versions.pop()
    if version not in (24, 26, 27):
        raise ValueError(f"FM{version} saves are not supported. Select an FM24, FM26 or FM27 save.")
    return version


def human_count(path: Path):
    index = read_index(path)
    if "humans" not in index.sections:
        return None
    humans = read_section(index, "humans")
    return struct.unpack_from("<H", humans, 8)[0] if len(humans) >= 10 else None


def fm24_context(path: Path):
    index = read_index(path)
    count = human_count(path)
    result = {"human_count": count, "clubs": []}
    if count != 1:
        return result
    summary = read_section(index, "save_game_summary")
    # FM24 Load Game summary: two length-prefixed strings (manager, current
    # club) followed by its in-game date. Club identity is verified against
    # the Rust club table; a blank/unemployed label never resolves to a club.
    if summary[:8] != bytes.fromhex("03017461642e1600"):
        return result
    from datetime import date, timedelta
    for at in range(8, len(summary) - 16):
        manager_size = struct.unpack_from("<I", summary, at)[0]
        if not 2 <= manager_size <= 100:
            continue
        next_at = at + 4 + manager_size
        if next_at + 4 > len(summary):
            continue
        club_size = struct.unpack_from("<I", summary, next_at)[0]
        end = next_at + 4 + club_size
        if not 1 <= club_size <= 100 or end + 4 > len(summary):
            continue
        try:
            manager = summary[at + 4:next_at].decode("utf-8")
            club = summary[next_at + 4:end].decode("utf-8")
        except UnicodeDecodeError:
            continue
        day, year = struct.unpack_from("<HH", summary, end)
        day &= 511
        if not (1 <= day <= 366 and 1901 <= year <= 2199) or not all(c.isprintable() for c in manager + club):
            continue
        clock = date(year, 1, 1) + timedelta(days=day - 1)
        if clock.year == year:
            result["clubs"].append({"name": club, "manager_name": manager})
    return result


def managed_context(save, path):
    if human_count(path) != 1:
        return None
    clubs = list(save.managed_clubs())
    if len(clubs) != 1:
        return None
    club = clubs[0]
    return {"id": club.club_uid, "name": club.club_short_name or club.club_name,
            "manager_name": club.manager_name}


def personality(p):
    return {key: getattr(p, field) if p else None for key, field in PERSONALITY.items()}


def role_name(name):
    return ROLE_NAMES.get(name, name.replace("_", " ").title())


def positive_int_list(values):
    if values is None:
        return None
    return [v for v in values if isinstance(v, int) and not isinstance(v, bool) and v > 0]


def best_position(pos):
    best_key = "?"
    best_val = 1
    for key in POSITIONS:
        val = pos.get(key)
        if isinstance(val, int) and not isinstance(val, bool) and val > best_val:
            best_key = key
            best_val = val
    return best_key


def player_row(p, version, nations):
    attrs = {key: getattr(p, field) if field in ("left_foot", "right_foot") else getattr(p.attributes, field)
             for key, field in zip(ATTR_KEYS, ATTR_NAMES)}
    pos = {("ST" if key == "stc" else key.upper()): value for key, value in asdict(p.positions).items()}
    born = p.birth_date
    c = p.contract
    kind = c.kind.raw if c and c.kind else None
    clauses = [{"kind": x.kind.raw, "condition": CLAUSES[x.kind.raw], "amount_usd": round(x.value * ANNUAL_USD[version] / 52), "parameter": x.parameter}
               for x in c.clauses if x.kind.raw in CLAUSES and x.value is not None] if c and c.clauses is not None else None
    tv_state = getattr(p, "transfer_value_state", None)
    return {
        # fmsave.uid is a save-local join key; use the actual person ID for notebooks.
        "uid": p.unique_id if p.unique_id is not None else p.uid,
        "uid_is_save_local": p.unique_id is None,
        "name": p.name, "age": p.age, "birth_year": born.year if born else None,
        "birth_month": born.month if born else None, "birth_day": born.day if born else None,
        "nation": nations.get(p.nation_id), "club": p.club_short_name or p.club_name,
        "ca": p.ability.current, "pa": p.ability.potential,
        "reputation": p.reputation.bucket, "height": p.height_cm, "weight": None,
        "attributes": attrs, "positions": pos, "best_position": best_position(pos),
        "personality": personality(p.personality),
        "foot": "L" if p.left_foot > p.right_foot else "R" if p.left_foot < p.right_foot else "E",
        "gender": None, "wage": None,
        "wage_annual_usd": round(c.wage * ANNUAL_USD[version]) if c and c.wage is not None else None,
        "contract_end": c.end.strftime("%d/%m/%Y") if c and c.end else None,
        "contract_type": "Full Contract" if kind == 1 else "Youth" if kind == 3 else None,
        "contract_terms": "Full Time" if kind == 1 else "Youth" if kind == 3 else None,
        # The current contract alone cannot prove absence of future professional terms.
        "professional_contract_signed": True if kind == 1 else None,
        "contract_listing_flags": None, "release_clauses": clauses,
        "home_grown_club_uids": positive_int_list(getattr(p, "home_grown_club_uids", None)),
        "home_grown_nation_ids": positive_int_list(getattr(p, "home_grown_nation_ids", None)),
        "transfer_value_raw": getattr(p, "transfer_value", None),
        "transfer_value_state": tv_state.value if hasattr(tv_state, "value") else tv_state,
    }


def staff_row(p, staff, version, nations):
    attrs = p.attributes.to_display_scale() if p.attributes else None
    rows = staff.get(p.uid, [])
    jobs = [role_name(x.job.label_text) for x in rows if x.job and x.job.raw >= 0 and x.job.label_text != "unknown"]
    ratings = next((x.job_ratings for x in rows if x.job_ratings is not None), None)
    preferences = {f"RolePreference_{role_name(k)}": v for k, v in asdict(ratings).items()} if ratings else {}
    return {
        "uid": p.unique_id if p.unique_id is not None else p.uid, "name": p.name,
        "age": p.age, "nation": nations.get(p.nation_id),
        "ca": p.ability.current if p.ability else None,
        "pa": p.ability.potential if p.ability else None,
        "attributes": {key: getattr(attrs, field) if attrs else None for key, field in STAFF_ATTRS.items()},
        "Role": jobs[0] if jobs else None,
        "PreferredRoles": ", ".join(k.removeprefix("RolePreference_") for k, v in preferences.items() if v is not None and v >= 15) if ratings else None,
        **preferences,
        "Club": "; ".join(dict.fromkeys(x.club_name for x in p.appointments)) or None,
        "Employment": p.employment.value,
    }


def read_save(path: Path, expected: int):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always", fmsave.FmsaveWarning)
        with fmsave.open(path, strict=True) as save:
            version = int(save.info.game.removeprefix("FM"))
            if version != expected or version not in (26, 27):
                raise ValueError("The save edition changed while loading. Try again after Football Manager finishes saving.")
            if save.info.game_date is None:
                raise ValueError("The save's in-game date could not be read.")
            # Nations have save-local IDs; never reuse the FM24 ordinal lookup.
            nations = {n.nation_id: f"Nation #{n.database_id}" for n in save.nations()}
            try:
                managed = managed_context(save, path)
            except fmsave.FmsaveError as error:
                managed = None
                warnings.warn(f"Current club could not be read: {error}", fmsave.FmsaveWarning)
            player_records = save.players()
            players = [player_row(p, version, nations) for p in player_records]
            for row, player in zip(players, player_records):
                row["my_club"] = None if managed is None or player.club_uid is None else player.club_uid == managed["id"]
            if not players:
                raise ValueError("No readable players found in this save build.")
            staff = {}
            for p in save.staff():
                staff.setdefault(p.uid, []).append(p)
            candidates = [staff_row(p, staff, version, nations) for p in save.staff_candidates()]
            result = {"players": players, "staff": candidates, "game_year": save.info.game_date.year,
                      "game_date": save.info.game_date.isoformat(), "fm_version": version, "managed_club": managed}
        result["reader_warnings"] = list(dict.fromkeys(str(w.message) for w in caught))[:10]
        return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("path", type=Path, nargs="?")
    parser.add_argument("output", type=Path, nargs="?")
    parser.add_argument("--probe", action="store_true")
    parser.add_argument("--fm24-context", action="store_true")
    parser.add_argument("--version", action="store_true")
    args = parser.parse_args()
    if args.version:
        print(f"foxy-reader 1; fmsave {fmsave.__version__}")
        return
    if args.path is None:
        parser.error("a save path is required")
    version = detect_version(args.path)
    if args.fm24_context:
        if version != 24:
            raise ValueError("Expected an FM24 save for the legacy manager context.")
        # Rust expects UTF-8, but Windows pipes can use a legacy code page.
        print(json.dumps(fm24_context(args.path), ensure_ascii=True))
        return
    if args.probe:
        print(version)
        return
    if args.output is None:
        parser.error("an output path is required")
    result = read_save(args.path, version)
    # The output is a private temporary file supplied by Rust, never the save.
    if args.output.resolve() == args.path.resolve():
        raise ValueError("Reader output must not overwrite a save.")
    args.output.write_text(json.dumps(result, ensure_ascii=False, allow_nan=False), encoding="utf-8")


if __name__ == "__main__":
    try:
        main()
    except (fmsave.FmsaveError, OSError, ValueError) as error:
        print(str(error), file=sys.stderr)
        sys.exit(1)
