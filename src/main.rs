mod config;
mod ignore;
mod scanner;
mod storage;

use std::env;
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

use storage::engine::SearchEngine;

type AppResult<T> = Result<T, Box<dyn std::error::Error>>;

/// Feeds documents into the engine and commits to disk when enough data has
/// accumulated. Errors are counted and logged, never silently dropped.
struct Indexer<'a> {
    engine: &'a mut SearchEngine,
    commit_threshold: usize,
    pending_bytes: usize,
    files: usize,
    documents: usize,
    errors: usize,
}

impl<'a> Indexer<'a> {
    fn new(engine: &'a mut SearchEngine, commit_threshold: usize) -> Self {
        Self {
            engine,
            commit_threshold,
            pending_bytes: 0,
            files: 0,
            documents: 0,
            errors: 0,
        }
    }

    fn add(&mut self, path: &str, content: &str) {
        if self.errors != 0 {
            return;
        }
        match self.engine.add_document(path, content) {
            Ok(()) => {
                self.documents += 1;
                self.pending_bytes += content.len().max(1);
            }
            Err(e) => {
                self.errors += 1;
                eprintln!("[ERROR] Failed to index {}: {}", path, e);
            }
        }
        if self.pending_bytes >= self.commit_threshold {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.errors != 0 || self.pending_bytes == 0 {
            return;
        }
        if let Err(e) = self.engine.commit() {
            self.errors += 1;
            eprintln!("[ERROR] Commit failed: {}", e);
            return;
        }
        self.pending_bytes = 0;
    }

    fn index_file(&mut self, path: &std::path::Path, content: &str) {
        let path_str = path.to_string_lossy();
        self.files += 1;
        if self.files % 1000 == 1 {
            println!("Indexing [{}] {} ...", self.files, path_str);
        }

        if content.len() <= self.commit_threshold {
            self.add(&path_str, content);
            return;
        }

        // Large file: split into line-aligned chunks so that one file never
        // exceeds the writer's memory budget.
        let chunk_size = (self.commit_threshold / 2).max(1);
        let mut buffer = String::with_capacity(chunk_size);
        let mut chunk_index = 1;

        for line in content.lines() {
            buffer.push_str(line);
            buffer.push('\n');
            if buffer.len() >= chunk_size {
                let chunk_path = format!("{}#chunk{}", path_str, chunk_index);
                self.add(&chunk_path, &buffer);
                buffer.clear();
                chunk_index += 1;
            }
        }
        if !buffer.is_empty() {
            let chunk_path = format!("{}#chunk{}", path_str, chunk_index);
            self.add(&chunk_path, &buffer);
        }
    }
}

/// Holds the current folder to scan and the index location. The scan folder
/// can be changed at runtime with `scan`.
struct Session {
    scan_path: PathBuf,
    storage_path: PathBuf,
}

impl Session {
    fn new() -> AppResult<Self> {
        let cfg = config::Config::default();
        let session = Self {
            scan_path: PathBuf::from(cfg.scan_path),
            storage_path: PathBuf::from(cfg.storage_path),
        };
        recover_interrupted_index_swap(&session.building_path(), &session.storage_path)?;
        Ok(session)
    }

    /// Temporary location the new index is built in before it replaces the old one.
    fn building_path(&self) -> PathBuf {
        let mut name = self.storage_path.clone().into_os_string();
        name.push(".building");
        PathBuf::from(name)
    }

    fn index(&self) -> AppResult<()> {
        if is_symlink_path(&self.scan_path) {
            return Err("Linked scan root refused".into());
        }
        if !self.scan_path.is_dir() {
            return Err(format!("not a folder: {}", self.scan_path.display()).into());
        }
        if self.storage_path.exists() && !self.storage_path.is_dir() {
            return Err(format!(
                "storage path exists and is not a folder: {}",
                self.storage_path.display()
            )
            .into());
        }
        if is_symlink_path(&self.storage_path) {
            return Err(format!(
                "refusing to replace symlink storage path: {}",
                self.storage_path.display()
            )
            .into());
        }
        println!("Scanning: {}", self.scan_path.display());

        let (num_threads, memory_per_thread) = config::calculate_writer_config();
        let commit_threshold = config::calculate_commit_threshold(memory_per_thread);

        // Build into a separate folder and swap it in only after success, so a
        // failed or empty scan never destroys the existing index.
        let building = self.building_path();
        if is_symlink_path(&building) {
            return Err(format!(
                "refusing to remove symlink build path: {}",
                building.display()
            )
            .into());
        }
        if self.storage_path.try_exists()? && !is_valid_index_dir(&self.storage_path) {
            return Err(
                "Unrecognized storage directory. Preserve it and use a clean working directory."
                    .into(),
            );
        }
        let building = building.with_file_name(format!(
            "storage_data.building-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        fs::create_dir(&building)?;
        let mut engine = SearchEngine::new(&building, num_threads, memory_per_thread)?;
        let storage_name = self
            .storage_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("storage_data");
        let backup_prefix = format!("{storage_name}.previous-");
        let (files, documents, index_errors, scan_errors) = {
            let mut indexer = Indexer::new(&mut engine, commit_threshold);
            let excluded = [self.storage_path.as_path(), building.as_path()];
            let root = self.scan_path.canonicalize()?;
            if excluded
                .iter()
                .any(|p| p.canonicalize().is_ok_and(|p| root.starts_with(p)))
            {
                return Err("Cannot index storage".into());
            }
            let prefixes = [backup_prefix.as_str(), "storage_data.building"];
            let scan_stats = scanner::scan_directory_excluding(
                &self.scan_path,
                &excluded,
                &prefixes,
                &mut |path, content| {
                    indexer.index_file(path, content);
                },
            )?;
            indexer.flush();
            (
                indexer.files,
                indexer.documents,
                indexer.errors,
                scan_stats.total_errors(),
            )
        };
        engine.finish_indexing()?;
        drop(engine);

        if files == 0 {
            eprintln!("Unpublished build retained at {}", building.display());
            return Err(format!(
                "no supported files found in {}; existing index left unchanged",
                self.scan_path.display()
            )
            .into());
        }
        if documents == 0 || index_errors > 0 {
            eprintln!("Unpublished build retained at {}", building.display());
            return Err(format!(
                "indexing failed with {index_errors} index error(s) ({documents} documents written from {files} files); existing index left unchanged"
            )
            .into());
        }
        if scan_errors != 0 {
            eprintln!("Unpublished build retained at {}", building.display());
            return Err(format!(
                "read errors detected ({scan_errors} error(s) vs {files} indexed file(s)); existing index left unchanged"
            )
            .into());
        }

        if SearchEngine::open_for_search(&building)?
            .reader
            .searcher()
            .num_docs()
            != documents as u64
        {
            return Err("Incomplete index".into());
        }
        let mut marker = fs::File::create_new(building.join(".gistfind-owned"))?;
        marker.write_all(b"GistFind-v1")?;
        marker.sync_all()?;
        drop(marker);
        replace_index_directory(&building, &self.storage_path)?;

        println!(
            "Indexed {} files ({} documents), {} errors",
            files, documents, scan_errors
        );
        Ok(())
    }

    fn search(&self, query: &str) -> AppResult<()> {
        if !self.storage_path.exists() {
            return Err("no index yet, run `index` first".into());
        }
        if !self.storage_path.is_dir() {
            return Err(format!(
                "storage path is not a folder: {}",
                self.storage_path.display()
            )
            .into());
        }
        if query.len() > 4096 {
            return Err("Query too long (4096 bytes maximum)".into());
        }
        if is_symlink_path(&self.storage_path) {
            return Err("Linked storage refused".into());
        }
        let engine = match SearchEngine::open_for_search(&self.storage_path) {
            Ok(engine) => engine,
            Err(e) => {
                log_technical_error("open_for_search", &e.to_string());
                return Err(user_friendly_index_error(&e).into());
            }
        };
        let results = match engine.search(query, 10) {
            Ok(results) => results,
            Err(e) => {
                log_technical_error("search", &e.to_string());
                return Err(user_friendly_index_error(&e).into());
            }
        };

        if results.is_empty() {
            println!("No matches found.");
        } else {
            println!("Index snapshot. Rebuild after moving or editing files.");
            println!("Found files (top {}):", results.len());
            for (i, path) in results.iter().enumerate() {
                println!("[{}] {}", i + 1, path);
            }
        }
        Ok(())
    }

    fn set_scan_path(&mut self, arg: &str) -> AppResult<()> {
        let arg = arg.trim().trim_matches('"');
        if arg.is_empty() {
            println!("Scan folder: {}", self.scan_path.display());
            return Ok(());
        }
        let path = PathBuf::from(arg);
        if !path.is_dir() {
            return Err(format!("not a folder: {}", arg).into());
        }
        self.scan_path = path;
        println!(
            "Scan folder set to {}. Run `index` to rebuild.",
            self.scan_path.display()
        );
        Ok(())
    }
}

fn user_friendly_index_error(error: &tantivy::TantivyError) -> &'static str {
    let msg = error.to_string();
    if msg.contains("meta.json") || msg.contains("FileDoesNotExist") || msg.contains("corrupt") {
        "index is missing or corrupted; run `index` to rebuild"
    } else if msg.contains("SchemaError") || msg.contains("field") {
        "index schema is incompatible; run `index` to rebuild"
    } else {
        "failed to access the index; run `index` to rebuild"
    }
}

fn log_technical_error(context: &str, _details: &str) {
    eprintln!("Index operation failed ({context})");
}

fn is_symlink_path(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink()
}

fn is_valid_index_dir(path: &Path) -> bool {
    if !path.is_dir()
        || is_symlink_path(path)
        || !path.join("meta.json").is_file()
        || !path.join(".managed.json").is_file()
    {
        return false;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    let mut files = Vec::new();
    for entry in entries {
        let Ok(e) = entry else { return false };
        if !e.file_type().is_ok_and(|t| t.is_file()) || is_symlink_path(&e.path()) {
            return false;
        }
        files.push(PathBuf::from(e.file_name()));
    }
    let Ok(engine) = SearchEngine::open_for_search(path) else {
        return false;
    };
    let managed = engine.index.directory().list_managed_files();
    engine.reader.searcher().num_docs() > 0
        && files.iter().all(|name| match name.to_str() {
            Some(".gistfind-owned") => {
                fs::read(path.join(name)).is_ok_and(|bytes| bytes == b"GistFind-v1")
            }
            Some(".managed.json" | "meta.json" | ".tantivy-meta.lock" | ".tantivy-writer.lock") => {
                true
            }
            _ => managed.contains(name),
        })
}

/// Replaces the index while keeping a recoverable copy until installation succeeds.
fn replace_index_directory(building: &Path, storage: &Path) -> io::Result<()> {
    if !is_valid_index_dir(building)
        || !fs::read(building.join(".gistfind-owned")).is_ok_and(|v| v == b"GistFind-v1")
        || (storage.try_exists()? && !is_valid_index_dir(storage))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("new index path is not a directory: {}", building.display()),
        ));
    }
    if storage.exists() && (!storage.is_dir() || is_symlink_path(storage)) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "existing storage path is not a regular directory: {}",
                storage.display()
            ),
        ));
    }
    if !storage.try_exists()? {
        fs::rename(building, storage)?;
        if !is_valid_index_dir(storage) {
            fs::rename(storage, building)?;
            return Err(io::Error::other("Installed index invalid"));
        }
        return Ok(());
    }

    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut backup_name = storage.as_os_str().to_os_string();
    backup_name.push(format!(".previous-{}-{nonce}", std::process::id()));
    let backup = PathBuf::from(backup_name);

    if backup.try_exists()? {
        return Err(io::Error::other("Backup collision"));
    }
    fs::rename(storage, &backup)?;
    if let Err(install_error) = fs::rename(building, storage) {
        return match fs::rename(&backup, storage) {
            Ok(()) => Err(install_error),
            Err(restore_error) => Err(io::Error::new(
                install_error.kind(),
                format!(
                    "could not install new index ({install_error}) or restore previous index ({restore_error}); previous index remains at {}",
                    backup.display()
                ),
            )),
        };
    }

    if !is_valid_index_dir(storage) {
        fs::rename(storage, building)?;
        fs::rename(backup, storage)?;
        return Err(io::Error::other("Installed index invalid"));
    }
    eprintln!("Previous index retained at {}", backup.display());
    Ok(())
}
fn recover_interrupted_index_swap(_building: &Path, storage: &Path) -> io::Result<bool> {
    if is_symlink_path(storage) || storage.try_exists()? {
        return Ok(false);
    }
    let Some(backup) = latest_previous_index_path(storage)? else {
        return Ok(false);
    };
    fs::rename(backup, storage)?;
    Ok(true)
}
fn latest_previous_index_path(storage: &Path) -> io::Result<Option<PathBuf>> {
    let parent = storage
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Some(storage_name) = storage.file_name().and_then(|name| name.to_str()) else {
        return Ok(None);
    };
    let prefix = format!("{storage_name}.previous-");

    let mut candidates = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Some(suffix) = name.strip_prefix(&prefix) else {
            continue;
        };
        let Some(timestamp) = suffix
            .rsplit('-')
            .next()
            .and_then(|part| part.parse::<u128>().ok())
        else {
            continue;
        };
        if entry.file_type()?.is_dir()
            && suffix.split_once('-').is_some_and(|(pid, stamp)| {
                pid.parse::<u32>().is_ok() && stamp.parse::<u128>().is_ok()
            })
        {
            candidates.push((timestamp, entry.path()));
        }
    }

    candidates.sort_by_key(|a| std::cmp::Reverse(a.0));
    for (_timestamp, path) in candidates {
        if is_valid_index_dir(&path) {
            return Ok(Some(path));
        }
        eprintln!("[WARN] Skipping invalid backup index at {}", path.display());
    }
    Ok(None)
}

fn print_help() {
    println!("Type a query to search the index.");
    println!("Commands:");
    println!("  index             rebuild the index from the scan folder");
    println!("  scan <folder>     change the scan folder (quotes allowed)");
    println!("  scan              show the current scan folder");
    println!("  find <query>      search for a query even if it equals a command name");
    println!("  help              show this help");
    println!("  quit              exit");
}

const MAX_REPL_LINE_BYTES: usize = 64 * 1024;

/// Reads one line from `reader` as raw bytes up to `MAX_REPL_LINE_BYTES`,
/// draining any overflow up to `\n` so memory remains bounded.
fn read_repl_line<R: BufRead>(reader: &mut R) -> io::Result<Option<Result<String, &'static str>>> {
    let mut buf = Vec::with_capacity(256);
    let mut read_any = false;
    let mut truncated = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        read_any = true;
        let newline = available.iter().position(|&b| b == b'\n');
        let consumed = newline.map_or(available.len(), |pos| pos + 1);
        let content_len = newline.unwrap_or(consumed);
        let remaining = MAX_REPL_LINE_BYTES.saturating_sub(buf.len());
        if remaining >= content_len {
            buf.extend_from_slice(&available[..content_len]);
        } else {
            truncated = true;
        }
        reader.consume(consumed);
        if newline.is_some() {
            break;
        }
    }

    if !read_any {
        return Ok(None);
    }
    if truncated {
        return Ok(Some(Err("input line exceeds maximum allowed length")));
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(text) => Ok(Some(Ok(text))),
        Err(_) => Ok(Some(Err("input is not valid UTF-8; line skipped"))),
    }
}

fn repl(session: &mut Session) -> AppResult<()> {
    print_help();
    println!("Scan folder: {}", session.scan_path.display());

    let stdin = io::stdin();
    let mut locked = stdin.lock();
    loop {
        print!("gistfind> ");
        io::stdout().flush()?;

        let line = match read_repl_line(&mut locked)? {
            None => {
                // End of input (Ctrl+D / Ctrl+Z).
                println!();
                break;
            }
            Some(Ok(text)) => text,
            Some(Err(msg)) => {
                eprintln!("Error: {msg}");
                continue;
            }
        };

        let input = line.trim();
        if input.is_empty() {
            continue;
        }

        // Single-letter aliases only trigger when given with no arguments so
        // queries like `i foo` or `s bar` are searched instead of executing a
        // command. `find <query>` remains available for exact command words.
        let (word, arg) = input
            .split_once(char::is_whitespace)
            .map(|(w, a)| (w, a.trim()))
            .unwrap_or((input, ""));

        let outcome = match (word, arg.is_empty()) {
            ("q" | "quit" | "exit", true) => break,
            ("h" | "help" | "?", true) => {
                print_help();
                Ok(())
            }
            ("i" | "index", true) => session.index(),
            ("s", true) => session.set_scan_path(""),
            ("scan", _) => session.set_scan_path(arg),
            ("find", false) => session.search(arg),
            _ => session.search(input),
        };

        if let Err(e) = outcome {
            eprintln!("Error: {}", e);
        }
    }
    Ok(())
}

fn main() -> AppResult<()> {
    let args: Vec<String> = env::args().collect();
    if is_symlink_path(Path::new(".gistfind.lock")) {
        return Err("Linked lock refused".into());
    }
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(".gistfind.lock")?;
    lock.try_lock()
        .map_err(|_| "Cannot lock index, another instance may be running")?;
    let mut session = Session::new()?;

    // No arguments: interactive mode.
    if args.len() < 2 {
        return repl(&mut session);
    }

    // One-shot mode: `gistfind index` or `gistfind <query>`.
    match args[1].as_str() {
        "index" => session.index(),
        _ => session.search(&args[1..].join(" ")),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{recover_interrupted_index_swap, replace_index_directory};

    #[test]
    fn invalid_install_preserves_unrelated_directories() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root =
            std::env::temp_dir().join(format!("gistfind-swap-test-{}-{nonce}", std::process::id()));
        let storage = root.join("storage_data");
        let building = root.join("storage_data.building");
        fs::create_dir_all(&storage).unwrap();
        fs::write(storage.join("marker"), "old index").unwrap();

        assert!(replace_index_directory(&building, &storage).is_err());
        assert_eq!(
            fs::read_to_string(storage.join("marker")).unwrap(),
            "old index"
        );

        fs::create_dir_all(&building).unwrap();
        fs::write(building.join("marker"), "new index").unwrap();
        assert!(replace_index_directory(&building, &storage).is_err());
        assert_eq!(fs::read(storage.join("marker")).unwrap(), b"old index");
        assert_eq!(fs::read(building.join("marker")).unwrap(), b"new index");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn interrupted_swap_restores_verified_previous_index() {
        use super::SearchEngine;
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "gistfind-recovery-test-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();

        let storage = root.join("storage_data");
        let building = root.join("storage_data.building");
        let backup = root.join(format!(
            "storage_data.previous-{}-{nonce}",
            std::process::id()
        ));
        {
            let mut engine = SearchEngine::new(&building, 1, 15_000_000).unwrap();
            engine
                .add_document("new.txt", "complete new index")
                .unwrap();
            engine.commit().unwrap();
            engine.finish_indexing().unwrap();
        }
        {
            let mut engine = SearchEngine::new(&backup, 1, 15_000_000).unwrap();
            engine.add_document("old.txt", "previous index").unwrap();
            engine.commit().unwrap();
            engine.finish_indexing().unwrap();
        }

        assert!(recover_interrupted_index_swap(&building, &storage).unwrap());
        assert!(storage.join("meta.json").is_file());
        assert!(!backup.exists());
        assert_eq!(
            SearchEngine::open_for_search(&storage)
                .unwrap()
                .search("previous", 1)
                .unwrap(),
            vec!["old.txt"]
        );

        // Simulate another interruption after the verified index was moved aside.
        fs::rename(&storage, &backup).unwrap();
        fs::rename(&building, root.join("unused-build")).unwrap();
        // A leftover build must be preserved and never used for recovery.
        fs::create_dir_all(&building).unwrap();
        fs::write(building.join("partial"), "broken").unwrap();
        assert!(recover_interrupted_index_swap(&building, &storage).unwrap());
        assert!(storage.join("meta.json").is_file());
        assert!(building.join("partial").exists());
        assert_eq!(
            SearchEngine::open_for_search(&storage)
                .unwrap()
                .search("previous", 1)
                .unwrap(),
            vec!["old.txt"]
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replace_index_directory_rejects_regular_file_storage() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "gistfind-replace-file-{}-{nonce}",
            std::process::id()
        ));
        let storage = root.join("storage_data");
        let building = root.join("storage_data.building");
        fs::create_dir_all(&building).unwrap();
        fs::write(&storage, "user data").unwrap();

        assert!(replace_index_directory(&building, &storage).is_err());
        assert_eq!(fs::read_to_string(&storage).unwrap(), "user data");

        fs::remove_dir_all(root).unwrap();
    }
}
