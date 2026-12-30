# GistFind

GistFind is a local full-text search tool for Windows and Linux. If you remember a phrase from a file but forgot its name, search for the phrase to get up to 10 matching file paths, ranked by relevance.

It indexes `.txt`, `.md`, `.rs`, `.json`, `.toml` and `.log` files. Indexing and search run offline.

[Download v0.2.8](https://github.com/CodeCra1t/GistFind/releases/tag/v0.2.8) · [Roadmap](#roadmap) · [Changelog](https://github.com/CodeCra1t/GistFind/releases) · [MIT license](LICENSE)

## Search a folder

Download and extract the x86-64 archive for your platform. Open a terminal in a private, writable directory where you want to keep the index. If you extracted the program there, run `.\GistFind.exe` on Windows or `./GistFind` on Linux.

At the GistFind prompt, choose a folder, build the index, then search. Replace the first path with an existing folder.

```text
scan "D:\Project Notes"
index
"connection timeout"
```

On Linux, the first command might be `scan "/home/alex/Project Notes"`. Double quotes around a search phrase keep the words together.

| At the prompt | What it does |
| --- | --- |
| `scan` | Show the folder selected for the next rebuild. |
| `scan <folder>` | Select a folder for this session. The current index stays active until you run `index`. |
| `index` | Rebuild the index from the selected folder and its subfolders. |
| `timeout` | Search for a word. |
| `find index` | Search for a word that would otherwise run a command. |
| `help` / `quit` | Show commands or exit. |

**Results are a snapshot.** Rebuild after editing, moving or deleting files, or changing exclusion rules. Each new session starts with `./test_docs` selected. To rebuild a different folder, select it again first.

### Run a single command

From the same working directory, pass a query to search the existing index. The only special command in this mode is `index`, which rebuilds from `./test_docs`.

```sh
./GistFind timeout
./GistFind index
```

On Windows, use `.\GistFind.exe` in place of `./GistFind`.

## Exclude files before indexing

Create a UTF-8 file named `.gistignore` in the folder you want to scan. For example, these rules skip dependency folders, the top-level drafts folder and log files except `keep.log`.

```text
# Put comments on separate lines.
node_modules/
/drafts/
*.log
!keep.log
```

Nested rule files apply within their own folders. The last matching rule wins. GistFind skips excluded directories entirely, so a rule inside one cannot bring a file back.

- Use `/` as the path separator on every platform. A leading `/` anchors a pattern to the folder containing the rule file. A trailing `/` matches directories only.
- `*` matches within a path component, `**` can span directories, and `?` matches one Unicode scalar value other than `/`. Matching ignores case on Windows.
- Each rule file allows up to 1,000,000 bytes, 4,096 rules and 1,024 bytes per rule. Unreadable or invalid rule files stop the rebuild.

## What gets indexed

| Input | Limits in v0.2.8 |
| --- | --- |
| Ordinary text files | First 2 MB, up to 20,000 lines |
| Files ending in lowercase `.log` | Up to 2 MB from each end, retaining up to 5,000 lines per end |
| Individual lines | Up to 64 KiB of input per line |
| Search queries | Up to 4,096 UTF-8 bytes |

Text outside these limits may be missing from results. Invalid UTF-8 in documents is replaced. Extension matching is case-insensitive, but uppercase `.LOG` uses the ordinary text limits in this version.

## Index storage and recovery

GistFind keeps one index in `./storage_data` per working directory. Only one instance can use that directory at a time. Use separate working directories for independent indexes.

A rebuild runs in a separate folder. If the scan reports errors or finds no supported files, the previous index stays in place. After a successful replacement, the old index remains in `storage_data.previous-*`. If the active directory is missing at startup, GistFind checks previous indexes for a valid backup. If the active index is corrupt, preserve it and rebuild in a clean working directory.

**Protect the index like the source files.** Backups and unfinished builds can use disk space and retain data you later exclude. GistFind does not detect secrets automatically.

## Roadmap

Our goal is to help you find a file even when you remember only the idea behind a passage. Search should stay fast and private, with no internet connection or cloud account required.

These are priorities and ideas for future releases. There are no fixed delivery dates.

### Near-term priorities

- Speed up indexing and reduce memory use on large collections.
- Update the index only for files that were added, changed or removed.
- Watch folders for changes so search results stay current between manual rebuilds.
- Improve ranking so the most useful matches appear first.

### More ways to find and read files

- Search inside PDF and DOCX documents.
- Find matches even when a query contains a typo.
- Preview matching passages with enough context to identify the right file.
- Offer a desktop interface alongside the command line.

### Longer-term ideas

- Explore on-device semantic search and local language models so you can ask questions in everyday language and find passages that use different words.
- Let other applications search a local index through an API or the Model Context Protocol (MCP).

## Build from source

Use a current stable Rust toolchain. GistFind uses Rust 2024, [Tantivy](https://github.com/quickwit-oss/tantivy) for full-text search and [sysinfo](https://github.com/GuillaumeGomez/sysinfo) to size the index writer.

```sh
git clone --branch v0.2.8 https://github.com/CodeCra1t/GistFind.git
cd GistFind
cargo build --release --locked
cargo test --locked
```

The executable is `target/release/GistFind` on Linux or `target\release\GistFind.exe` on Windows.
