Foxy Scout v2.2.0 adds automatic save-edition detection and desktop builds for Windows and Linux.

- Detects FM24, FM26 and FM27 from metadata inside the save, including imported careers. No edition selector is needed.
- Keeps the existing Rust FM24 reader and bundles fmsave 0.15.0 for FM26/27. Installed apps need no separate Python installation.
- Searches the default save folders for all three editions, including Windows Documents, macOS Application Support and Linux Steam/Proton folders. Custom folders remain available.
- Shows the detected edition beside the save date. Unsupported or unreadable layouts produce an error; reader notes appear in the app.
- Removes redundant header labels and promotional About text.

## Downloads

- macOS Apple Silicon or Intel: download the matching ZIP and move Foxy Scout.app to Applications. Requires macOS 13 or newer. Ad-hoc signed; not Apple-notarized.
- Windows x64: run the setup EXE. The installer provisions WebView2 if needed. The installer is unsigned.
- Linux x64: use the DEB on Ubuntu 22.04+/Debian 12+, or make the AppImage executable and run it. AppImage systems need FUSE 2 or AppImage extraction support.

## Save coverage

FM24 was checked against a local career save. FM26 and FM27 were tested with fictional binary save fixtures and the bundled reader; real FM26/27 career saves were unavailable for this release. Build coverage follows fmsave 0.15.0. Some staff fields, listing flags, future professional contracts and nationality labels remain unknown on newer formats. Nationalities without a name mapping appear as database IDs. Unknown values are excluded from numeric comparisons and contract-status searches.

Stored amounts remain normalized USD using Foxy Scout's version-specific conversion model. Values and role projections remain estimates. Save files are read only.

Download SHA256SUMS.txt alongside your installer/archive to verify its checksum.
