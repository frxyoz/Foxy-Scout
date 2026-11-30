`fm26-synthetic.fm` and `fm27-synthetic.fm` contain fictional names and records. They are not private career saves.

Generated from the MIT-licensed [fmsave](https://github.com/rhiever/fmsave) fixture builders at commit `d3b5653cdf30d27535282ef3be5f4e70f6343881`:

- FM26: `tests.fixtures.career.career_fragment()`.
- FM27: `tests.test_fm27_player_partial.fm27_player_path()`, with the fictional nation table from `tests.fixtures.nations.nation_table_bytes()` and an empty `humans` section added through `tests.test_fm27_experimental.fm27_fragment()`.

These exercise actual container decompression, edition detection and binary decoding. They do not establish compatibility with every real save build. The upstream license is included in `licenses/fmsave-MIT.txt`.
