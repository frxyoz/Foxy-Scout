Foxy Scout v2.2.1 fixes FM24 professional-contract status and missing player names, with scouting and wage-display improvements.

- Reads the status of secondary contract records to distinguish unsigned offers from agreed future professional terms. Agreements with any club count, including future agreements for unregistered players.
- Uses the save date, contract ownership, record counts and structural checks to avoid counting expired or unrelated terms. Unsupported or inconsistent records remain Unknown.
- The youth-prospect preset includes No or unknown. Strict No remains available, and contract-status columns display Yes, No or Unknown explicitly.
- Fixes missing names when a player references the final entry of an FM24 name table.
- Refreshes cached saves automatically to apply the corrected decoding.
- Includes the My club search, weekly wage displays, and scouting-interface refinements since v2.2.0.

FM24 contract states were validated against in-game Contract pages and a full local-save replay. Filtering, sorting and CSV export were checked together; current wages, contract dates and release clauses were preserved.

## Downloads

- macOS Apple Silicon or Intel: download the matching ZIP and move Foxy Scout.app to Applications. Requires macOS 13 or newer. Ad-hoc signed; not Apple-notarized.
- Windows x64: run the setup EXE. The installer provisions WebView2 if needed. The installer is unsigned.
- Linux x64: use the DEB on Ubuntu 22.04+/Debian 12+, or make the AppImage executable and run it. AppImage systems need FUSE 2 or AppImage extraction support.

## Save coverage

FM24 was checked against a local career save. FM26 and FM27 were tested with fictional binary save fixtures and the bundled reader; real FM26/27 career saves were unavailable for this release. Build coverage follows fmsave 0.15.0. Some staff fields, listing flags, future professional contracts and nationality labels remain unknown on newer formats. Nationalities without a name mapping appear as database IDs. Unknown values are excluded from numeric comparisons and strict Yes/No contract filters. The youth preset explicitly includes No or unknown; choose No to require a decoded unsigned status.

Stored amounts remain normalized USD using Foxy Scout's version-specific conversion model. Values and role projections remain estimates. Save files are read only.

Download SHA256SUMS.txt alongside your installer/archive to verify its checksum.
