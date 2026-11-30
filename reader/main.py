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


def personality(p):
    return {key: getattr(p, field) if p else None for key, field in PERSONALITY.items()}


def role_name(name):
    return ROLE_NAMES.get(name, name.replace("_", " ").title())


def player_row(p, version, nations):
    attrs = {key: getattr(p, field) if field in ("left_foot", "right_foot") else getattr(p.attributes, field)
             for key, field in zip(ATTR_KEYS, ATTR_NAMES)}
    pos = {("ST" if key == "stc" else key.upper()): value for key, value in asdict(p.positions).items()}
    born = p.birth_date
    c = p.contract
    kind = c.kind.raw if c and c.kind else None
    clauses = [{"condition": CLAUSES[x.kind.raw], "amount_usd": round(x.value * ANNUAL_USD[version] / 52), "parameter": x.parameter}
               for x in c.clauses if x.kind.raw in CLAUSES and x.value is not None] if c else None
    return {
        # fmsave.uid is a save-local join key; use the actual person ID for notebooks.
        "uid": p.unique_id if p.unique_id is not None else p.uid,
        "name": p.name, "age": p.age, "birth_year": born.year if born else None,
        "birth_month": born.month if born else None, "birth_day": born.day if born else None,
        "nation": nations.get(p.nation_id), "club": p.club_short_name or p.club_name,
        "ca": p.ability.current, "pa": p.ability.potential,
        "reputation": p.reputation.bucket, "height": p.height_cm, "weight": None,
        "attributes": attrs, "positions": pos, "personality": personality(p.personality),
        "foot": "L" if p.left_foot > p.right_foot else "R" if p.left_foot < p.right_foot else "E",
        "gender": None, "wage": None,
        "wage_annual_usd": round(c.wage * ANNUAL_USD[version]) if c and c.wage is not None else None,
        "contract_end": c.end.strftime("%d/%m/%Y") if c and c.end else None,
        "contract_type": "Full Contract" if kind == 1 else "Youth" if kind == 3 else None,
        "contract_terms": "Full Time" if kind == 1 else "Youth" if kind == 3 else None,
        # The current contract alone cannot prove absence of future professional terms.
        "professional_contract_signed": True if kind == 1 else None,
        "contract_listing_flags": None, "release_clauses": clauses,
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
            players = [player_row(p, version, nations) for p in save.players()]
            if not players:
                raise ValueError("No readable players found in this save build.")
            staff = {}
            for p in save.staff():
                staff.setdefault(p.uid, []).append(p)
            candidates = [staff_row(p, staff, version, nations) for p in save.staff_candidates()]
            result = {"players": players, "staff": candidates, "game_year": save.info.game_date.year,
                      "game_date": save.info.game_date.isoformat(), "fm_version": version}
        result["reader_warnings"] = list(dict.fromkeys(str(w.message) for w in caught))[:10]
        return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("path", type=Path, nargs="?")
    parser.add_argument("output", type=Path, nargs="?")
    parser.add_argument("--probe", action="store_true")
    parser.add_argument("--version", action="store_true")
    args = parser.parse_args()
    if args.version:
        print(f"foxy-reader 1; fmsave {fmsave.__version__}")
        return
    if args.path is None:
        parser.error("a save path is required")
    version = detect_version(args.path)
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
