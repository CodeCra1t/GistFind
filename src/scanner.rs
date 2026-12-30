use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use crate::ignore::IgnoreRules;

/// Upper bound on the bytes read from one file in head-only mode and for the
/// head part of log files. Keeps single huge lines from exhausting memory.
const MAX_HEAD_BYTES: usize = 2_000_000;
/// Bounds memory use when an input contains one enormous line.
const MAX_LINE_BYTES: usize = 64 * 1024;
/// Log tails are useful, but must have a fixed memory ceiling too.
const MAX_TAIL_BYTES: usize = 2_000_000;
/// Prevents stack overflow on extremely deep directory trees or cycles.
const MAX_WALK_DEPTH: usize = 64;

/// Reads one line while retaining at most `max_bytes`; excess bytes are drained
/// from the input so the next call still starts at the next line.
fn read_line_limited<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>> {
    let mut bytes = Vec::with_capacity(max_bytes.min(MAX_LINE_BYTES));
    let mut read_any = false;

    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }

        read_any = true;
        let newline = available.iter().position(|&byte| byte == b'\n');
        let consumed = newline.map_or(available.len(), |position| position + 1);
        let content_len = newline.unwrap_or(consumed);
        let retain = content_len.min(max_bytes.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&available[..retain]);
        reader.consume(consumed);

        if newline.is_some() {
            break;
        }
    }

    if !read_any {
        return Ok(None);
    }

    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

pub(crate) fn open_input(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x00200000);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(0o400000);
    }
    let f = options.open(path)?;
    let m = f.metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("Reparse point refused"));
        }
    }
    if !m.is_file() || crate::is_symlink_path(path) {
        return Err(io::Error::other("Unexpected file type"));
    }
    Ok(f)
}

fn read_safe_content(path: &Path) -> io::Result<String> {
    let is_log = path.extension().and_then(|s| s.to_str()) == Some("log");

    if is_log {
        read_head_and_tail(path, 5000, 5000)
    } else {
        read_head_only(path, 20_000)
    }
}

fn read_head_only(path: &Path, limit: usize) -> io::Result<String> {
    let mut reader = BufReader::new(std::io::Read::take(
        open_input(path)?,
        MAX_HEAD_BYTES as u64,
    ));
    let mut content = String::new();

    for _ in 0..limit {
        let remaining = MAX_HEAD_BYTES.saturating_sub(content.len());
        if remaining == 0 {
            break;
        }
        let Some(line) = read_line_limited(&mut reader, remaining.min(MAX_LINE_BYTES))? else {
            break;
        };
        content.push_str(&line);
        if content.len() < MAX_HEAD_BYTES {
            content.push('\n');
        }
    }
    Ok(content)
}

fn read_head_and_tail(path: &Path, head_limit: usize, tail_limit: usize) -> io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = open_input(path)?;
    let size = file.metadata()?.len();
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_HEAD_BYTES as u64)
        .read_to_end(&mut bytes)?;
    let start = size
        .saturating_sub(MAX_TAIL_BYTES as u64)
        .max(bytes.len() as u64);
    if start > bytes.len() as u64 {
        bytes.push(b'\n');
        eprintln!("[WARN] log middle omitted: {}", path.display());
    }
    file.seek(SeekFrom::Start(start))?;
    file.take(MAX_TAIL_BYTES as u64).read_to_end(&mut bytes)?;
    let mut reader = std::io::Cursor::new(bytes);

    let mut head: Vec<String> = Vec::new();
    let mut head_bytes = 0usize;
    let mut tail: VecDeque<String> = VecDeque::with_capacity(tail_limit);
    let mut tail_bytes = 0usize;
    let mut skipped = 0usize;

    while let Some(line) = read_line_limited(&mut reader, MAX_LINE_BYTES)? {
        if head.len() < head_limit && head_bytes + line.len() < MAX_HEAD_BYTES {
            head_bytes += line.len();
            head.push(line);
        } else {
            let line_bytes = line.len() + 1;
            while !tail.is_empty()
                && (tail.len() >= tail_limit || tail_bytes + line_bytes > MAX_TAIL_BYTES)
            {
                if let Some(oldest) = tail.pop_front() {
                    tail_bytes = tail_bytes.saturating_sub(oldest.len() + 1);
                }
                skipped += 1;
            }
            if tail_limit > 0 && line_bytes <= MAX_TAIL_BYTES {
                tail_bytes += line_bytes;
                tail.push_back(line);
            } else {
                skipped += 1;
            }
        }
    }

    if skipped == 0 {
        // Whole file fits into head + tail: nothing was skipped.
        head.extend(tail);
        return Ok(head.join("\n"));
    }

    let mut result = head.join("\n");
    result.push_str(&format!(
        "\n\n--- [GistFind: skipped {} lines in middle] ---\n\n",
        skipped
    ));
    let tail_lines: Vec<String> = tail.into_iter().collect();
    result.push_str(&tail_lines.join("\n"));
    Ok(result)
}

/// Counts recoverable scan failures so the caller can include them in its summary.
#[derive(Default, Debug)]
pub struct ScanStats {
    pub directory_errors: usize,
    pub entry_errors: usize,
    pub file_errors: usize,
}

impl ScanStats {
    pub fn total_errors(&self) -> usize {
        self.directory_errors + self.entry_errors + self.file_errors
    }
}

/// Scans `root` recursively. Entries matched by `.gistignore` in `root` are skipped;
/// ignored folders are not entered at all.
#[allow(dead_code)]
pub fn scan_directory<F>(root: &Path, f: &mut F) -> io::Result<ScanStats>
where
    F: FnMut(&Path, &str),
{
    scan_directory_excluding(root, &[], &[], f)
}

/// Scans `root` recursively while skipping any directory/path listed in
/// `excluded` and any directory whose name starts with one of
/// `excluded_dir_prefixes` (such as `storage_data.previous-`).
/// Supports hierarchical `.gistignore` files in `root` and subdirectories.
pub fn scan_directory_excluding<F>(
    root: &Path,
    excluded: &[&Path],
    excluded_dir_prefixes: &[&str],
    f: &mut F,
) -> io::Result<ScanStats>
where
    F: FnMut(&Path, &str),
{
    let mut rule_stack: Vec<(String, IgnoreRules)> = Vec::new();
    if !root.is_dir() {
        return Ok(ScanStats {
            directory_errors: 1,
            ..Default::default()
        });
    }
    if crate::is_symlink_path(root) {
        return Err(io::Error::other("Linked scan root refused"));
    }
    let root_rules = IgnoreRules::load(root)?;
    if !root_rules.is_empty() {
        rule_stack.push((String::new(), root_rules));
    }
    let excluded_canonical: Vec<std::path::PathBuf> = excluded
        .iter()
        .filter_map(|p| fs::canonicalize(p).ok())
        .collect();
    let mut stats = ScanStats::default();
    walk(
        root,
        root,
        &mut rule_stack,
        &excluded_canonical,
        excluded_dir_prefixes,
        0,
        &mut stats,
        f,
    )?;
    Ok(stats)
}

fn is_ignored_by_stack(stack: &[(String, IgnoreRules)], relative: &str, is_dir: bool) -> bool {
    let mut ignored = false;
    for (prefix, rules) in stack {
        let local_rel = if prefix.is_empty() {
            relative
        } else if let Some(rest) = relative
            .strip_prefix(prefix.as_str())
            .and_then(|r| r.strip_prefix('/'))
        {
            rest
        } else {
            continue;
        };
        if let Some(decision) = rules.match_override(local_rel, is_dir) {
            ignored = decision;
        }
    }
    ignored
}

fn is_excluded_dir_prefix(path: &Path, prefixes: &[&str]) -> bool {
    if prefixes.is_empty() {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    #[cfg(windows)]
    {
        let lower = name.to_lowercase();
        prefixes
            .iter()
            .any(|p| lower.starts_with(&p.to_lowercase()))
    }
    #[cfg(not(windows))]
    {
        prefixes.iter().any(|p| name.starts_with(p))
    }
}

fn is_excluded(path: &Path, excluded_canonical: &[std::path::PathBuf]) -> bool {
    if excluded_canonical.is_empty() {
        return false;
    }
    let Some(name) = path.file_name() else {
        return false;
    };
    if !excluded_canonical
        .iter()
        .any(|ex| ex.file_name() == Some(name))
    {
        return false;
    }
    if let Ok(canonical) = fs::canonicalize(path) {
        return excluded_canonical.contains(&canonical);
    }
    false
}

fn is_reparse_point_or_symlink(path: &Path, file_type: &fs::FileType) -> bool {
    if file_type.is_symlink() {
        return true;
    }
    #[cfg(windows)]
    if file_type.is_dir() {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        if let Ok(meta) = fs::symlink_metadata(path) {
            return (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0;
        }
    }
    false
}

/// Path of `path` relative to `root`, with `/` as separator on every platform.
fn relative_path(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

#[allow(clippy::too_many_arguments)]
fn walk<F>(
    root: &Path,
    dir: &Path,
    rule_stack: &mut Vec<(String, IgnoreRules)>,
    excluded_canonical: &[std::path::PathBuf],
    excluded_dir_prefixes: &[&str],
    depth: usize,
    stats: &mut ScanStats,
    f: &mut F,
) -> io::Result<()>
where
    F: FnMut(&Path, &str),
{
    if depth > MAX_WALK_DEPTH {
        eprintln!(
            "[WARN] Skipping {} (max directory depth {} exceeded)",
            dir.display(),
            MAX_WALK_DEPTH
        );
        stats.directory_errors += 1;
        return Ok(());
    }

    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("[WARN] Can not read directory {}: {}", dir.display(), e);
            stats.directory_errors += 1;
            return Ok(());
        }
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                eprintln!("[WARN] Bad directory entry in {}: {}", dir.display(), e);
                stats.entry_errors += 1;
                continue;
            }
        };
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(e) => {
                eprintln!("[WARN] Can not stat {}: {}", path.display(), e);
                stats.entry_errors += 1;
                continue;
            }
        };

        // Do not follow symlinks or Windows reparse points (junctions): a link
        // can point outside the scan root and pull unrelated or sensitive files
        // into the index or cause a directory cycle.
        let (is_dir, is_file) = if is_reparse_point_or_symlink(&path, &file_type) {
            (false, false)
        } else {
            (file_type.is_dir(), file_type.is_file())
        };

        if is_dir
            && (is_excluded(&path, excluded_canonical)
                || is_excluded_dir_prefix(&path, excluded_dir_prefixes))
        {
            continue;
        }
        if !is_dir && is_excluded(&path, excluded_canonical) {
            continue;
        }

        if path.to_str().is_none() {
            return Err(io::Error::other("Non Unicode path"));
        }
        let rel = relative_path(root, &path);
        if is_ignored_by_stack(rule_stack, &rel, is_dir) {
            continue;
        }

        if is_dir {
            let nested_rules = IgnoreRules::load(&path)?;
            let pushed = !nested_rules.is_empty();
            if pushed {
                rule_stack.push((rel, nested_rules));
            }
            walk(
                root,
                &path,
                rule_stack,
                excluded_canonical,
                excluded_dir_prefixes,
                depth + 1,
                stats,
                f,
            )?;
            if pushed {
                rule_stack.pop();
            }
        } else if is_file && is_supported_file(&path) {
            match read_safe_content(&path) {
                Ok(content) => f(&path, &content),
                Err(e) => {
                    eprintln!("[WARN] Can not index file {}: {}", path.display(), e);
                    stats.file_errors += 1;
                }
            }
        }
    }
    Ok(())
}

fn is_supported_file(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(|s| s.to_str()) {
        ext.eq_ignore_ascii_case("txt")
            || ext.eq_ignore_ascii_case("md")
            || ext.eq_ignore_ascii_case("rs")
            || ext.eq_ignore_ascii_case("json")
            || ext.eq_ignore_ascii_case("toml")
            || ext.eq_ignore_ascii_case("log")
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Cursor;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{read_line_limited, scan_directory};

    #[test]
    fn oversized_line_is_bounded_and_drained() {
        let mut input = Cursor::new(format!("{}\nnext\r\n", "x".repeat(100_000)));

        let first = read_line_limited(&mut input, 32).unwrap().unwrap();
        assert_eq!(first.len(), 32);
        assert_eq!(
            read_line_limited(&mut input, 32).unwrap().as_deref(),
            Some("next")
        );
        assert_eq!(read_line_limited(&mut input, 32).unwrap(), None);
    }

    #[test]
    fn scan_reports_directory_read_errors() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "gistfind-scan-error-test-{}-{nonce}.txt",
            std::process::id()
        ));
        fs::write(&root, "not a directory").unwrap();

        let stats = scan_directory(&root, &mut |_, _| {}).unwrap();
        assert_eq!(stats.directory_errors, 1);
        assert_eq!(stats.total_errors(), 1);

        fs::remove_file(root).unwrap();
    }
}
