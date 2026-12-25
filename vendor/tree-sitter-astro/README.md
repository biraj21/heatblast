# tree-sitter-astro

A copy of the Astro grammar in [tree-sitter-astro-next](https://github.com/PRRPCHT/tree-sitter-astro-next) 0.1.1, as published on crates.io (commit `15a3b95bf444b68b698dfb2ae6921d33e464b9f8`). It's under MIT or Apache 2.0, at your choice; [LICENSE](LICENSE) is the file it came with.

It's here for one change to `src/scanner.c`. The scanner calls itself for each template string inside another's `${}`, with no limit, so a file with some thousands of them inside each other overflowed the stack and took Heatblast, and every agent in it, down. Showing the file in a diff was enough. `MAX_TEMPLATE_DEPTH` now stops it at 100; any `${` deeper than that is read as plain text.

`src/parser.c`, `src/tag.h` and `src/tree_sitter/` are exactly as published. The Rust side is only what loads the grammar: the queries aren't copied, as `src/highlight.rs` has Heatblast's own.

The overflow is [reported](https://github.com/virchau13/tree-sitter-astro/issues/42) on the original grammar, whose `src/scanner.c` is the same as this one's was. If the published crate gets a limit of its own, use it again and delete this folder. How this was found, and what was tried first, is in [the notes](../../docs/notes.md), under Design.
