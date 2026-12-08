# Reading

Read only through nodewise, never the source files (a hook blocks Read, Grep, `cat`, `rg`, `git diff`
on them).

- `nodewise context <names> "<texts>"`: in one call, returns short named nodes whole and long or
  text-matched nodes as signature + matching lines with file line numbers, plus doc matches, within
  10,000 chars (`--budget`). Pass `--full` for whole bodies or `--raw` to skip small-model
  summarisation on large results.
- `nodewise find <name or text or question>`: searches node names, struct fields / enum variants
  (`Type.field`), modules, code lines, and docs/non-code files in one call. Multi-word questions
  that match no literal text automatically run semantic search.
- `nodewise search "<what it does>"`: finds nodes by description over cached one-line summaries (offline
  BM25 + optional small-model rerank; `--raw` for offline BM25).
- `nodewise show <node|Type.field|module|doc>...`: accepts several targets at once. Add `--match <text>`,
  `--lines A-B` (or `node:A-B`), `--body`, or `--full`.
- `nodewise callers <node|Type.field> [--lines] [--all]`, `nodewise callees <node>`, `nodewise map`,
  `nodewise shape '(text) -> number'`, `nodewise unused`, `nodewise only <node>`.
