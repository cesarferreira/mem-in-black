# Changelog

All notable changes to this project will be documented in this file.

## [0.7.0] - 2026-12-13

### 🚀 Features

- Make install use the release recipe
- Mib eval --replay --judge grades recalled records with a model ([#46](https://github.com/cesarferreira/mem-in-black/issues/46))

### 🐛 Bug Fixes

- *(bench)* Stop failing agents that add a regression test or drop an unquoted full stop ([#47](https://github.com/cesarferreira/mem-in-black/issues/47))

### 📚 Documentation

- Publish the task benchmark results and link them from the README ([#48](https://github.com/cesarferreira/mem-in-black/issues/48))
## [0.6.0] - 2026-12-10

### 🚀 Features

- Mib eval --replay --semantic measures what semantic recall adds ([#45](https://github.com/cesarferreira/mem-in-black/issues/45))

### 🐛 Bug Fixes

- Hook commands use $HOME so settings work across machines

### ⚡ Performance

- Prompt recall reads indexes instead of whole records ([#42](https://github.com/cesarferreira/mem-in-black/issues/42))
- The worker stops rescanning the store while idle ([#43](https://github.com/cesarferreira/mem-in-black/issues/43))
- Hooks skip per-commit fsyncs and search semantically while writing ([#44](https://github.com/cesarferreira/mem-in-black/issues/44))

### ⚙️ Miscellaneous Tasks

- Update yanked serde and pin-project-lite in Cargo.lock ([#40](https://github.com/cesarferreira/mem-in-black/issues/40))
## [0.5.0] - 2026-12-09

### 🚀 Features

- Mib eval --replay measures prompt recall on a real store ([#39](https://github.com/cesarferreira/mem-in-black/issues/39))

### 🐛 Bug Fixes

- A pasted image no longer recalls unrelated records about images ([#37](https://github.com/cesarferreira/mem-in-black/issues/37))
- Recall matches "remove" with "removed" and "removes" ([#38](https://github.com/cesarferreira/mem-in-black/issues/38))
## [0.4.2] - 2026-12-07

### ⚡ Performance

- Tool results no longer wait for mib to record the tool ([#36](https://github.com/cesarferreira/mem-in-black/issues/36))
## [0.4.1] - 2026-12-02

### ⚡ Performance

- Recall no longer waits for the worker to finish embedding a document ([#35](https://github.com/cesarferreira/mem-in-black/issues/35))
## [0.4.0] - 2026-11-30

### 🚀 Features

- The worker restarts itself after mib is upgraded ([#34](https://github.com/cesarferreira/mem-in-black/issues/34))
## [0.3.2] - 2026-11-30

### 🐛 Bug Fixes

- Repair Pi startup extension parsing
- Forget removes a turn's summary and keeps it gone ([#14](https://github.com/cesarferreira/mem-in-black/issues/14))
- Redact PGP keys, one-line keys and common token forms ([#15](https://github.com/cesarferreira/mem-in-black/issues/15))
- A passing test whose name contains "failed" is not a failed check ([#16](https://github.com/cesarferreira/mem-in-black/issues/16))
- A turn with over 60 records keeps its request in the summary ([#17](https://github.com/cesarferreira/mem-in-black/issues/17))
- Empty path variables and git before 2.31 no longer misplace data ([#18](https://github.com/cesarferreira/mem-in-black/issues/18))
- The worker's summary and embedding threads survive errors ([#19](https://github.com/cesarferreira/mem-in-black/issues/19))
- Conventions that differ only in case no longer stall consolidation ([#20](https://github.com/cesarferreira/mem-in-black/issues/20))
- Recall runs git before taking the write lock and holds its session cap ([#21](https://github.com/cesarferreira/mem-in-black/issues/21))
- A capture cut through an emoji no longer drops the event ([#22](https://github.com/cesarferreira/mem-in-black/issues/22))
- An interrupted model download no longer leaves partial files behind ([#24](https://github.com/cesarferreira/mem-in-black/issues/24))
- Install refuses a Codex MCP entry that already points to a URL ([#25](https://github.com/cesarferreira/mem-in-black/issues/25))
- Mib why reads git's untranslated message for an uncommitted file ([#29](https://github.com/cesarferreira/mem-in-black/issues/29))
- Stats show 1M and 1B instead of 1000k and 1000M ([#30](https://github.com/cesarferreira/mem-in-black/issues/30))
- Install keeps the key order of the JSON configs it edits ([#31](https://github.com/cesarferreira/mem-in-black/issues/31))

### ⚡ Performance

- Index the per-prompt project count and stop rescanning for unembedded records ([#23](https://github.com/cesarferreira/mem-in-black/issues/23))
- Forget finds summaries and deliveries by index instead of scanning ([#33](https://github.com/cesarferreira/mem-in-black/issues/33))

### ⚙️ Miscellaneous Tasks

- Give only the release job a write token and match make ci to CI ([#26](https://github.com/cesarferreira/mem-in-black/issues/26))
- Drop fs2, trim tokio features and share the env switch check ([#27](https://github.com/cesarferreira/mem-in-black/issues/27))
- Build Linux release binaries on Ubuntu 22.04 for an older glibc ([#32](https://github.com/cesarferreira/mem-in-black/issues/32))
## [0.3.1] - 2026-11-24

### 🐛 Bug Fixes

- Label Mem in Black Codex hooks

### 📚 Documentation

- Add a How it works diagram to the README ([#11](https://github.com/cesarferreira/mem-in-black/issues/11))
- Trim the README to scannable sections ([#12](https://github.com/cesarferreira/mem-in-black/issues/12))
## [0.3.0] - 2026-11-24

### 🚀 Features

- Recall earlier work when an agent edits a file or reruns a check ([#3](https://github.com/cesarferreira/mem-in-black/issues/3))
- Add a task benchmark for memory against no memory ([#4](https://github.com/cesarferreira/mem-in-black/issues/4))
- Explain a line or file with mib why ([#5](https://github.com/cesarferreira/mem-in-black/issues/5))
- Rank recall by whether earlier deliveries were used ([#6](https://github.com/cesarferreira/mem-in-black/issues/6))
- Remember abandoned, reverted and disputed approaches and recall them first when a file is edited again ([#7](https://github.com/cesarferreira/mem-in-black/issues/7))
- Condense repeated work into project facts ([#8](https://github.com/cesarferreira/mem-in-black/issues/8))

### 🐛 Bug Fixes

- Address review findings in dead ends, judging, facts and mib why ([#9](https://github.com/cesarferreira/mem-in-black/issues/9))

### 📚 Documentation

- Plan point-of-action memory ([#2](https://github.com/cesarferreira/mem-in-black/issues/2))
- Add screenshot and crates.io badges to README header
- Document installing from crates.io

### ⚙️ Miscellaneous Tasks

- Publish mem-in-black to crates.io
## [0.2.0] - 2026-11-21

### 🚀 Features

- Download through the GitHub CLI when a plain download fails
- Write summary titles and outcomes with Claude Haiku
- Scope handoffs to the current Git branch and worktree

### 📚 Documentation

- Explain installing from the private repository
- Drop the private repository install note
- Highlight cross-agent handoffs and recall costs

### 🧪 Testing

- Keep capture fixtures independent of Claude login
## [0.1.1] - 2026-11-20

### 💼 Other

- Stop building release binaries for Intel Macs
## [0.1.0] - 2026-11-20

### 🚀 Features

- Show recent memory when sessions start
- Add a local startup preview for Pi
- Install MCP for OpenCode, Pi, and Oh My Pi
- Distill each turn into a structured local summary
- Capture reads, searches, web lookups and edit sizes
- Forget records and supersede outdated ones
- Add a retrieval benchmark over claude-mem history
- Match word forms in search with stemming
- Add local semantic search with calibrated recall
- Show usage stats and estimated token savings
- Show download progress when enabling embeddings
- Unload the embedding model when idle
- Halve embedding memory and cap worker CPU
- Install into T3 Code's Codex and Claude Code providers
- [**breaking**] Rename QuietMem to Mem in Black (mib)
- Add a live project-colored memory viewer
- Show agent badges in the memory viewer
- Capture OpenCode, Pi, and Oh My Pi sessions
- Recall verified project work across agents
- Render Markdown in the memory viewer
- Rename the app to mem-in-black
- Print the viewer URL from mib open
- Make work summaries accurate and readable
- Show which recalled files changed and how often recall is used
- Show work outcomes in the startup preview
- Tell agents when to search memory
- Install release binaries with a curl script

### 🐛 Bug Fixes

- Support placing the memory database on local disk
- Recall past outcomes instead of repeating old prompts
- Import databases from current claude-mem releases
- Return results for natural-language searches
- Ignore harness notifications in recall and capture
- Keep semantic queries fast while the worker backfills
- Stop automatic recall from injecting unrelated records
- Close Markdown that shortened records leave open
- Start the summary rebuild before the viewer serves

### 💼 Other

- Build local Rust memory service for coding agents

### 🚜 Refactor

- Drop support for the quietmem and meminblack names

### 📚 Documentation

- Use Rust CLI template for README
- Make local-only defaults explicit
- Note semantic search in the parity summary
- Summarize benefits and costs at a glance
- Tighten the README and document T3 Code

### 🎨 Styling

- Format the viewer launch test

### 🧪 Testing

- Make the viewer launch test independent of the umask

### ⚙️ Miscellaneous Tasks

- Adopt standard Rust CLI scaffold
