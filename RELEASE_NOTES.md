Foxy Scout v2.2.2 fixes an FM24 loading error on Windows. Saves containing accented or non-Latin names in the manager summary could fail with “Invalid manager context” or a save reader error.

Install the update and reopen your existing save. You can keep the original club and manager names. No save conversion is needed.

## Downloads

- macOS Apple Silicon or Intel: download the matching ZIP and move Foxy Scout.app to Applications. Requires macOS 13 or newer. Ad-hoc signed; not Apple-notarized.
- Windows x64: run the setup EXE. The installer provisions WebView2 if needed. The installer is unsigned.
- Linux x64: use the DEB on Ubuntu 22.04+/Debian 12+, or make the AppImage executable and run it. AppImage systems need FUSE 2 or AppImage extraction support.

## Save coverage

FM24 was checked against a local career save. FM26 and FM27 were tested with fictional binary save fixtures and the bundled reader; real FM26/27 career saves were unavailable for this release. Build coverage follows fmsave 0.15.0. Some staff fields, listing flags, future professional contracts and nationality labels remain unknown on newer formats. Nationalities without a name mapping appear as database IDs. Unknown values are excluded from numeric comparisons and strict Yes/No contract filters. The youth preset explicitly includes No or unknown; choose No to require a decoded unsigned status.

Stored amounts remain normalized USD using Foxy Scout's version-specific conversion model. Values and role projections remain estimates. Save files are read only.

Download SHA256SUMS.txt alongside your installer/archive to verify its checksum.
