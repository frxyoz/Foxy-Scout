Foxy Scout v2.3.0 gives the scouting table more room and recovers missing FM24 contracts in long player records.

## What's new

- See more players at once with a compact toolbar, clearer sorting and selection, and updated light and dark themes.
- Find filters faster and see which changes still need applying. Review ratings, comparisons, shortlists and notes in redesigned player and staff views.
- Use the export dialog and keyboard guide in smaller windows. Closing either returns focus to where you were.
- Recover missing wages and valuation estimates for affected FM24 players. The reader checks both player and club identifiers before accepting a contract beyond the previous search limit.

Reopen your save after installing. Foxy Scout rebuilds its cache automatically. Recovered wages can also change estimates for other players because valuations use the wage distribution across the save.

## Downloads

- macOS Apple Silicon or Intel: download the matching ZIP and move Foxy Scout.app to Applications. Requires macOS 13 or newer. Ad-hoc signed; not Apple-notarized.
- Windows x64: run the setup EXE. The installer provisions WebView2 if needed. The installer is unsigned.
- Linux x64: use the DEB on Ubuntu 22.04+/Debian 12+, or make the AppImage executable and run it. AppImage systems need FUSE 2 or AppImage extraction support.

## Save coverage

FM24 was checked against a local career save. FM26 and FM27 were tested with fictional binary save fixtures and the bundled reader; real FM26/27 career saves were unavailable for this release. Build coverage follows fmsave 0.15.0. Some staff fields, listing flags, future professional contracts and nationality labels remain unknown on newer formats. Nationalities without a name mapping appear as database IDs. Unknown values are excluded from numeric comparisons and strict Yes/No contract filters. The youth preset explicitly includes No or unknown; choose No to require a decoded unsigned status.

Stored amounts remain normalized USD using Foxy Scout's version-specific conversion model. Values and role projections remain estimates. Save files are read only.

Download SHA256SUMS.txt alongside your installer/archive to verify its checksum.
