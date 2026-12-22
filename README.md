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
- Keep named player shortlists, notes and tags in local scouting notebooks. View and remove applied filters above the results.
- Display and export values in euros or US dollars. Edit the USD-per-euro rate in Settings.
- Customize CSV exports: all filtered rows or a row range, current table or all columns, comma/semicolon/tab separators, and optional headers. Review row and column counts before saving.
- Keep save files local. The reader does not modify saves.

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

## Updates and release signing

Foxy Scout updates itself from signed GitHub Releases on macOS (Apple Silicon and Intel), Windows x64 (NSIS installer) and Linux x64 (AppImage). Debian package installs are not updated in place; use your package manager to install a newer DEB or switch to the AppImage to receive in-app updates. Local and manual builds remain unsigned for updates.

**Initial upgrade (bootstrap):** releases that predate the in-app updater cannot update themselves. Install one current release manually from GitHub Releases; later releases can be installed from the app. The updater checks `latest.json` on the latest GitHub release and verifies downloads against the public key in `src-tauri/tauri.conf.json`.

**Version bump:** keep the `version` identical in `package.json`, the `[package]` section of `src-tauri/Cargo.toml` and `src-tauri/tauri.conf.json`, then tag the commit `v{version}` (for example `v2.4.0`) and push the tag. The release builds stay unsigned; in the publish job, the macOS `.app.tar.gz`, Windows setup `.exe` and Linux `.AppImage` are signed and `latest.json` is written only after all signatures succeed. Artifacts are then checksummed and published together.

**Signing key setup and secure backup:** generate the signing key pair once locally, outside this repository, for example with `node_modules/.bin/tauri signer generate -w ~/.tauri/foxy-scout.key`. Keep the private key file owner-only (`chmod 600`) and outside the checkout, and never commit it, print it or paste it into logs or issues. Put only the generated public key in `src-tauri/tauri.conf.json` under `plugins.updater.pubkey`. Keep an encrypted offline backup of the private key, such as in a password manager or encrypted backup media. Losing the private key means existing installed apps cannot verify future updates; recovery requires a new key plus one manual reinstall by users.

**GitHub secrets:** in the repository's Settings → Secrets and variables → Actions, add `TAURI_SIGNING_PRIVATE_KEY` with the full contents of the private key file. If the key has a password, also add `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`. The publish job exposes these secrets only to the manifest-signing step; do not place them in other jobs, workflow files or remote scripts.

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
