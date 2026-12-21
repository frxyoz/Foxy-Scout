<h1 align="center">Foxy Scout</h1>
<p align="center"><img src="assets/icon.png" alt="Foxy Scout icon" width="256"></p>

Foxy Scout reads FM24, FM26 and FM27 saves on macOS, Windows and Linux. It detects the edition from the save metadata and provides searchable player and staff tables. The desktop app is built with Rust, Tauri, React and TypeScript.

## Screenshots

**Player scouting** — browse ability, potential, positions and transfer values in the light theme.

![Current player scouting workspace in the light theme, with populated results and search filters](assets/screenshot-players.png)

**Player reports** — inspect attributes, positional familiarity, role ratings and contract details.

![Player report showing attribute groups, a position map and role ratings](assets/screenshot-report.png)

**Staff scouting** — review coaching, scouting and medical attributes in the dark theme.

![Current staff scouting workspace in the dark theme, with populated staff results and role filters](assets/screenshot-staff.png)

All screenshots use fictional demo data. Refresh them from the current interface with `node scripts/capture_readme.mjs` after installing dependencies and Playwright Chromium (`npx playwright install chromium`).

## Features

- Filter players by age, ability, position, role rating, nationality, club, contract and estimated price.
- Inspect player reports with attributes, positional familiarity, role ratings, contract details and value estimates.
- Compare up to six players across player attributes and contract information.
- Search staff and review coaching, scouting, medical and mental attributes. Compare up to six staff members side by side.
- **Quick Load** the newest stable on-disk save from explicitly linked files for your current career while FM stays open.
- Run **Ranked search** with exact hard filters and bounded weighted attribute sums, offline by default or across an optional cluster.
- Plan new signings in **Squad planner** with fixed retained offsets (transfer budget, weekly wage ceiling, and homegrown quotas) and local competition-specific homegrown overrides.
- Keep named player shortlists, notes and tags in local scouting notebooks. View and remove applied filters above the results.
- Display and export values in euros or US dollars. Edit the USD-per-euro rate in Settings.
- Customize CSV exports: all filtered rows or a row range, current table or all columns, comma/semicolon/tab separators, and optional headers. Review row and column counts before saving.
- Keep save files local. The reader does not modify saves.

## Recruitment quick start

Foxy Scout runs **standalone and offline by default**. No PostgreSQL server,
worker process, or network configuration is required for scouting, Quick Load,
ranked search, or squad planning.

### Quick Load

1. Load a save from your career, then open **Quick Load** in the header bar.
2. Link only save files that belong to the same career.
3. Click **Quick Load** to read the newest stable on-disk save file while FM stays open.

Quick Load checks stability before reading and shows filename, timestamp, and
in-game date. It does **not** read unsaved Football Manager progress or process
memory. When career identity is unavailable or ambiguous, select the file
explicitly.

### Ranked search

1. Open **Ranked search** from the workspace controls.
2. Set hard filters (such as age, estimated fee, or weekly wage in your display currency) and adjust the weighted attribute sum for the slot/role you want to score.
3. Run the search locally (`local` mode) for fast offline scans and full exports, or leave `auto` to stay local unless an optional cluster is configured and worthwhile.

Unknown hard-filter inputs are excluded and reported rather than treated as
zero. Exact tie-breaking and unrounded currency comparisons are preserved.

### Squad planner, retained offsets, and homegrown evidence

1. Open **Squad planner** to optimize **new signings only** against the loaded save (current table filters are ignored; fees and wages are estimates).
2. Enter your **retained squad offsets**:
   - Transfer budget applies to new signing fees.
   - **Retained weekly payroll** is deducted from your total weekly wage ceiling (enter `0` explicitly if none).
   - **Retained club-trained count** and **Retained association-trained count** are deducted from your required minimums (floored at `0`).
3. Under **Manage players**, mark excluded or retained player IDs (mutually exclusive) and manage competition-specific **homegrown training overrides** (club and association training are tracked separately).
   - Overrides are saved locally per career, competition rule, and revision, labeled with a **Manual override** provenance badge, and can be cleared with **Reset**.
   - Unknown training status never satisfies a homegrown minimum and is never inferred from nationality.
   - Effective evidence and offsets are frozen into each job input; the planner does not make sales or retention decisions.

### Optional cluster mode and monitoring

Cluster mode is opt-in and configured strictly on the backend via environment
variables (see [docs/cluster.md](docs/cluster.md) for full configuration,
security boundaries, and CLI commands):

- **Default (standalone)**: Uses the bounded local CPU pool and local SQLite job journal with zero external services.
- **Optional cluster**: Set `FSS_DATABASE_URL` (local Unix socket or loopback IP only) for PostgreSQL-backed coordination (`foxy-coordinator`) and run one or more mTLS workers (`foxy-worker`). Workers pull projected scouting payloads over mutual TLS and receive no database credentials or raw save files.
- **Bounded autoscaler**: `foxy-scaler` is an optional CLI tool that starts and drains local sibling `foxy-worker` processes up to `FSS_SCALER_MAX` based on live queue demand. It is never started automatically by the desktop app.
- **Cluster monitor**: Open **Cluster monitor** from the header menu to inspect active worker sessions, queue depth, capacity, incumbent score history, and `desired_extra_workers` when a cluster is configured (or confirm offline standalone mode when unconfigured).

### Measurements and known limitations

Reproducible loopback benchmarks (optimization, distributed ranked search, and
worker/coordinator/hedge recovery drills) live in
[docs/benchmarks.md](docs/benchmarks.md) with sanitized raw records in
[docs/benchmarks/loopback.log](docs/benchmarks/loopback.log).

Key limitations to keep in mind:

- **Single-host loopback benchmarks only**: Measured on one Apple M4 host over loopback mTLS and disposable PostgreSQL 14 (`fsync=off`); results do not establish multi-host latency, network-partition, or disk-durability guarantees.
- **Distributed ranked search overhead**: At 12,288 players, local in-process search (`1.60 ms` p50 warm) is far faster than loopback cluster search (`372.73 ms` p50 warm at 4 workers, `~2.97 MB` TLS bytes). Use local mode on single workstations.
- **Optimization scaling**: Cluster optimization incurs ~35% single-worker overhead (`2537.43 ms` vs `1882.04 ms` serial), then speeds up to `1.12x` serial (`1.52x` vs 1w) at 2 workers and `1.25x` serial (`1.68x` vs 1w) at 4 workers on the 7-slot benchmark fixture.
- **Squad planner scope**: No sales or retention decisions; retained payroll and homegrown totals are manual inputs (never silently assumed zero); `time_limit_ms` is not yet supported on cluster submissions.
- **Save access**: Reads stable on-disk saves only (no unsaved FM progress, no FM writes, no automation or memory access).

## Scouting notebooks

Open **Shortlists & notes** above the player results and create a notebook for your career. Create a named shortlist, then open a player report to add that player, write notes or save comma-separated tags. The shortlist view and tag selector work together with the applied scouting filters; CSV export uses those visible, sorted results.

Notebooks are stored locally in the app. Save paths start separately: under **Manage notebooks**, select an existing notebook when loading another save from the same career. Start a new notebook for a different career, even if you reuse a save filename. Missing players remain on shortlists when a later save no longer contains them. Deleting a shortlist keeps player notes.

In either workspace, enable **Compare**, select two to six rows and choose **Compare selected**. Player and staff selections are independent. Applied-filter buttons remove individual conditions immediately; unapplied changes are still marked separately.

## My club

Choose **My club** in Saved searches to filter players at the human manager's current club. It resolves the club from the loaded save and updates when you change saves or jobs. Unemployed, unidentified, and multiple-manager saves do not select a club automatically. Club membership uses decoded team/club identities, rather than a name substring.


## Currency

Player tables, comparisons and reports show **weekly wages** (annual normalized USD divided by 52). The annual wage remains available as a separate column. Both periods use the selected display currency and export as separate fields.

Money values are decoded into a normalized USD amount using the edition-specific conversion model. Settings can display and export euros using an editable exchange rate. The current parser does not extract a native euro denomination from a save; it uses the normalized values produced by the save data model.

## Run from source

Install Node.js 20.19+ or 22.12+, Rust stable, and the [Tauri platform prerequisites](https://v2.tauri.app/start/prerequisites/).

```sh
export PATH="$HOME/.cargo/bin:$PATH"
npm ci
npm run tauri -- dev
```

Building a desktop app also requires Python 3.12+ to package the FM26/27 reader. Create a build environment once (on Windows, use `.venv-reader\Scripts\python`):

```sh
python3 -m venv .venv-reader
.venv-reader/bin/python -m pip install -r reader/requirements.txt
```

`npm run tauri -- dev` and `npm run tauri -- build` prepare the native reader automatically. Set `FSS_PYTHON` to choose another Python executable. Installed releases include the interpreter and reader, so users do not need Python.

On macOS, build and install the desktop app with:

```sh
./scripts/build_app.sh
```

On Windows, `npm run tauri -- build --bundles nsis` creates a setup EXE. On Linux, `npm run tauri -- build --bundles deb,appimage` creates a DEB and AppImage. Install the Tauri prerequisites for your system first. The release workflow builds natively for Windows x64, Linux x64, Apple Silicon and Intel Macs, tests the reader, and publishes all assets only after every build succeeds.

## Supported saves

The edition is read from `save_game_summary`, not the filename or original database version. FM24 uses the Rust decoder; FM26/27 use the bundled MIT-licensed [fmsave 0.15.0](https://github.com/rhiever/fmsave) reader. Unknown builds follow its schema checks and produce reader notes or an error instead of falling back to FM24 offsets. The app never writes a save.

Available fields depend on the edition. FM26/27 listing flags, absence of future professional contracts, weight and some staff fields remain unknown. Nationalities use save-local to database-ID joins and appear as `Nation #<database ID>` where country names are unavailable. FM26/27 money retains the existing version-specific USD normalization model. See [release notes](RELEASE_NOTES.md) for validation coverage.

Save discovery covers all three editions in macOS Application Support, the system Documents folder (including redirected Windows Documents), Linux data folders, and default Steam/Proton prefixes. You can also select any save or custom directory.

## Validation

```sh
python -m pytest reader -q
node scripts/build_desktop.mjs
cargo test --manifest-path src-tauri/Cargo.toml --no-default-features --lib
npm test
npm run test:e2e
```

The checked-in FM26/27 saves contain fictional data; see [fixture provenance](tests/fixtures/README.md). Private career saves are never committed or uploaded.

## License

Football Manager is a trademark of Sports Interactive Limited. Foxy Scout is an unofficial fan project and is not affiliated with Sports Interactive or SEGA.

### Recruitment searches

In **Saved searches**, choose **Youth prospects before professional terms** to apply the built-in player search immediately: ages 15–16, PA 150–200, decoded youth contract terms, and professional-contract status **No or unknown**, sorted by highest PA. The preset is always available and cannot be overwritten, renamed, or deleted; save a copy under a new name to customize it. Choose **No** in the professional-contract column filter to require a decoded unsigned status. **Yes** includes both current professional contracts and agreed future professional terms with any club. Unknown means the relevant structure is unsupported or unreadable; the broader preset includes these prospects for checking in FM. Check **Approach to Sign** in FM for willingness, eligibility, compensation, and transfer restrictions; this is a scouting search, not a guarantee of a free signing. The search identifies young players by age and terms, not by a newgen flag.

Staff filters include **Current role** and **Preferred role**. Multiple choices within either filter match any selected role; the two filters combine. Preferred roles use the save's job preference ratings at 15/20 or above, independently of the current job. Every decoded role rating is also available under **Column filters** for a custom minimum, including when hidden from the table. Role preferences are decoded ratings and may differ from FM's displayed Preferred Jobs list. Missing data remains unknown and does not match a selected role. Staff saved searches, active-filter chips, and CSV exports preserve these conditions.

FM24 contract types come from the terms header preceding the clause table, rather than being inferred from age, wages, or an expiry date. Future professional terms are decoded from the secondary records' status prefixes, with record ownership and structural bounds checked. Pending or competing offers do not count as agreed terms. The unsigned and provisionally agreed youth states were checked against in-game Contract pages. Staff jobs come from the employment prefix, and the job-rating block requires its date-marker framing and one unambiguous match. These layouts were cross-checked against a local FM24 save and the public [fmsave reader](https://github.com/rhiever/fmsave); an independent comparison of every FM24 role label against in-game screens remains pending. The cache schema was updated so previously loaded saves are re-read with the new fields.

Contract type and professional-contract status columns appear only while their corresponding column filters are applied. Resetting or removing those conditions removes the columns again, including when an older saved layout contained them.

Dropdown choices use Foxy Scout menus instead of operating-system menus. Long lists have a search field and two columns on desktop; the column-filter selector also groups choices by attribute category. Menus stay within the window, support keyboard navigation and Escape, and adapt to narrow windows.
