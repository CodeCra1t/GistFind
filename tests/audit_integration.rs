use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_GistFind")
}

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(prefix: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "gistfind-audit-{prefix}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn docs(&self) -> PathBuf {
        self.root.join("test_docs")
    }

    fn storage(&self) -> PathBuf {
        self.root.join("storage_data")
    }

    fn building(&self) -> PathBuf {
        self.root.join("storage_data.building")
    }

    fn write_doc(&self, rel: &str, content: &str) {
        let path = self.docs().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(bin_path())
            .current_dir(&self.root)
            .args(args)
            .output()
            .unwrap()
    }

    fn run_stdin(&self, input: &str) -> Output {
        let mut child = Command::new(bin_path())
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn integration_index_search_and_reindex() {
    let ws = TempWorkspace::new("reindex");
    ws.write_doc("alpha.txt", "uniquealpha content here");
    ws.write_doc("beta.md", "uniquebeta markdown body");
    ws.write_doc("gamma.rs", "fn uniquegamma() {}");
    ws.write_doc("delta.json", r#"{"key": "uniquedelta"}"#);
    ws.write_doc("epsilon.toml", "name = \"uniqueepsilon\"");
    ws.write_doc("zeta.log", "INFO uniquezeta started");
    ws.write_doc("skip.bin", "uniqueskipbinary");

    let idx = ws.run(&["index"]);
    assert!(idx.status.success(), "stderr: {}", stderr_str(&idx));
    let out = stdout_str(&idx);
    assert!(
        out.contains("Indexed 6 files (6 documents), 0 errors"),
        "got: {out}"
    );

    for (q, expected) in [
        ("uniquealpha", "alpha.txt"),
        ("uniquebeta", "beta.md"),
        ("uniquegamma", "gamma.rs"),
        ("uniquedelta", "delta.json"),
        ("uniqueepsilon", "epsilon.toml"),
        ("uniquezeta", "zeta.log"),
    ] {
        let res = ws.run(&[q]);
        assert!(
            res.status.success(),
            "search {q} failed: {}",
            stderr_str(&res)
        );
        let s = stdout_str(&res);
        assert!(
            s.contains(expected),
            "search {q} expected {expected}, got: {s}"
        );
    }

    let skip = ws.run(&["uniqueskipbinary"]);
    assert!(skip.status.success());
    assert!(stdout_str(&skip).contains("No matches found."));

    // Re-index after removing alpha and adding omega.
    fs::remove_file(ws.docs().join("alpha.txt")).unwrap();
    ws.write_doc("omega.txt", "uniqueomega fresh document");

    let idx2 = ws.run(&["index"]);
    assert!(idx2.status.success(), "stderr: {}", stderr_str(&idx2));

    assert!(stdout_str(&ws.run(&["uniquealpha"])).contains("No matches found."));
    assert!(stdout_str(&ws.run(&["uniqueomega"])).contains("omega.txt"));
}

#[test]
fn empty_reindex_preserves_previous_working_index() {
    let ws = TempWorkspace::new("preserve");
    ws.write_doc("keep.txt", "survivorword");
    assert!(ws.run(&["index"]).status.success());

    // Remove all supported files, leave only unsupported file.
    fs::remove_file(ws.docs().join("keep.txt")).unwrap();
    ws.write_doc("ignored.exe", "binary");

    let failed = ws.run(&["index"]);
    assert!(!failed.status.success());
    assert!(stderr_str(&failed).contains("existing index left unchanged"));

    // Previous index must still be searchable.
    let res = ws.run(&["survivorword"]);
    assert!(res.status.success());
    assert!(stdout_str(&res).contains("keep.txt"));
}

#[test]
fn missing_scan_folder_preserves_previous_index_and_errors_cleanly() {
    let ws = TempWorkspace::new("missing-scan");
    ws.write_doc("ok.txt", "stillalive");
    assert!(ws.run(&["index"]).status.success());

    fs::remove_dir_all(ws.docs()).unwrap();
    let failed = ws.run(&["index"]);
    assert!(!failed.status.success());
    assert!(stderr_str(&failed).contains("not a folder"));

    let res = ws.run(&["stillalive"]);
    assert!(res.status.success());
    assert!(stdout_str(&res).contains("ok.txt"));
}

#[test]
fn gistignore_double_star_slash_must_respect_segment_boundary() {
    let ws = TempWorkspace::new("ignore-boundary");
    ws.write_doc(
        ".gistignore",
        "**/test.rs\n*.log\n!keep.log\nnode_modules/\n/drafts/\n",
    );
    ws.write_doc("test.rs", "token_exact_root");
    ws.write_doc("sub/test.rs", "token_exact_sub");
    ws.write_doc("mytest.rs", "token_partial_root");
    ws.write_doc("sub/mytest.rs", "token_partial_sub");
    ws.write_doc("debug.log", "token_ignored_log");
    ws.write_doc("keep.log", "token_kept_log");
    ws.write_doc("node_modules/pkg/index.txt", "token_node_mod");
    ws.write_doc("drafts/a.txt", "token_root_draft");
    ws.write_doc("sub/drafts/b.txt", "token_sub_draft");

    let idx = ws.run(&["index"]);
    assert!(idx.status.success(), "stderr: {}", stderr_str(&idx));

    assert!(stdout_str(&ws.run(&["token_exact_root"])).contains("No matches found."));
    assert!(stdout_str(&ws.run(&["token_exact_sub"])).contains("No matches found."));
    assert!(stdout_str(&ws.run(&["token_ignored_log"])).contains("No matches found."));
    assert!(stdout_str(&ws.run(&["token_kept_log"])).contains("keep.log"));
    assert!(stdout_str(&ws.run(&["token_node_mod"])).contains("No matches found."));
    assert!(stdout_str(&ws.run(&["token_root_draft"])).contains("No matches found."));
    assert!(stdout_str(&ws.run(&["token_sub_draft"])).contains("b.txt"));

    // Defect check: `**/test.rs` must NOT ignore `mytest.rs` or `sub/mytest.rs`!
    let partial_root = stdout_str(&ws.run(&["token_partial_root"]));
    let partial_sub = stdout_str(&ws.run(&["token_partial_sub"]));
    assert!(
        partial_root.contains("mytest.rs"),
        "BUG: **/test.rs wrongly ignored mytest.rs! got: {partial_root}"
    );
    assert!(
        partial_sub.contains("mytest.rs"),
        "BUG: **/test.rs wrongly ignored sub/mytest.rs! got: {partial_sub}"
    );
}

#[test]
fn gistignore_comments_do_not_consume_rule_limit() {
    let ws = TempWorkspace::new("ignore-comments");
    let mut ignore_content = String::new();
    for i in 0..4100 {
        ignore_content.push_str(&format!("# comment {i}\n"));
    }
    ignore_content.push_str("secret.txt\n");
    ws.write_doc(".gistignore", &ignore_content);
    ws.write_doc("secret.txt", "shouldbeignoredtoken");
    ws.write_doc("public.txt", "shouldbefoundtoken");

    assert!(ws.run(&["index"]).status.success());
    let secret = stdout_str(&ws.run(&["shouldbeignoredtoken"]));
    assert!(
        secret.contains("No matches found."),
        "BUG: comments consumed MAX_IGNORE_RULES and dropped secret.txt rule! got: {secret}"
    );
    assert!(stdout_str(&ws.run(&["shouldbefoundtoken"])).contains("public.txt"));
}

#[test]
fn uppercase_extensions_are_indexed() {
    let ws = TempWorkspace::new("uppercase-ext");
    ws.write_doc("NOTES.TXT", "uppercaseexttoken");
    ws.write_doc("README.MD", "uppercasemdtoken");

    let idx = ws.run(&["index"]);
    assert!(idx.status.success(), "stderr: {}", stderr_str(&idx));
    let s1 = stdout_str(&ws.run(&["uppercaseexttoken"]));
    let s2 = stdout_str(&ws.run(&["uppercasemdtoken"]));
    assert!(
        s1.contains("NOTES.TXT"),
        "BUG: NOTES.TXT skipped due to case-sensitive extension check! got: {s1}"
    );
    assert!(
        s2.contains("README.MD"),
        "BUG: README.MD skipped due to case-sensitive extension check! got: {s2}"
    );
}

#[test]
fn incomplete_building_does_not_overwrite_valid_backup_on_recovery() {
    let ws = TempWorkspace::new("recovery-incomplete");
    ws.write_doc("good.txt", "goodbackuptoken");
    assert!(ws.run(&["index"]).status.success());

    // Move valid index to .previous-<pid>-<ts>, leave an incomplete .building dir (no meta.json).
    let backup = ws.root.join("storage_data.previous-999-999999999");
    fs::rename(ws.storage(), &backup).unwrap();
    fs::create_dir_all(ws.building()).unwrap();
    fs::write(ws.building().join("partial.tmp"), "incomplete").unwrap();

    let res = ws.run(&["goodbackuptoken"]);
    assert!(
        res.status.success(),
        "BUG: recovery promoted incomplete building dir and broke backup! stderr: {}",
        stderr_str(&res)
    );
    let out = stdout_str(&res);
    assert!(
        out.contains("good.txt"),
        "BUG: valid backup lost! got: {out}"
    );
}

#[test]
fn search_on_empty_storage_dir_does_not_create_index_files() {
    let ws = TempWorkspace::new("readonly-search");
    fs::create_dir_all(ws.storage()).unwrap();

    let res = ws.run(&["anything"]);
    assert!(
        !res.status.success(),
        "BUG: search succeeded on empty storage dir (created empty index)! stdout: {}",
        stdout_str(&res)
    );
    assert!(
        !ws.storage().join("meta.json").exists(),
        "BUG: search created meta.json in empty storage dir!"
    );
}

#[test]
fn self_scan_does_not_index_storage_data() {
    let ws = TempWorkspace::new("self-scan");
    ws.write_doc("hello.txt", "normaldoctoken");
    assert!(ws.run(&["index"]).status.success());

    // Scan root directory `.`, which contains `storage_data/` and `storage_data.building/`.
    let out = ws.run_stdin("scan .\nindex\npath\nquit\n");
    assert!(out.status.success(), "stderr: {}", stderr_str(&out));
    let s = stdout_str(&out);
    assert!(
        !s.contains("storage_data"),
        "BUG: self-scan indexed storage_data JSON files! stdout: {s}"
    );
}

#[test]
fn search_edge_cases_and_repl_commands() {
    let ws = TempWorkspace::new("search-edge");
    ws.write_doc("edge.txt", "hello world index quit help");
    ws.write_doc("unicode.txt", "привет мир тест кириллицы");
    assert!(ws.run(&["index"]).status.success());

    for q in [
        "",
        "   ",
        "\"unclosed",
        "[bad",
        "path:edge",
        "content:hello",
        "AND OR NOT",
    ] {
        let res = ws.run(&[q]);
        assert!(
            res.status.success(),
            "search '{q}' crashed: {}",
            stderr_str(&res)
        );
    }

    let cyr = ws.run(&["кириллицы"]);
    assert!(cyr.status.success());
    assert!(stdout_str(&cyr).contains("unicode.txt"));

    let repl_out =
        ws.run_stdin("help\nscan\nfind index\nfind quit\nscan nonexistent_dir_xyz\nquit\n");
    assert!(repl_out.status.success());
    let s = stdout_str(&repl_out);
    assert!(s.contains("edge.txt"), "REPL `find index` failed: {s}");
    assert!(stderr_str(&repl_out).contains("not a folder"));
}

#[test]
fn large_log_and_giant_line_do_not_hang_or_oom() {
    let ws = TempWorkspace::new("large-log");
    let mut big_log = String::new();
    big_log.push_str("HEADMARKER_START first line\n");
    for i in 0..20_000 {
        big_log.push_str(&format!("middle line number {i} filler text content\n"));
    }
    big_log.push_str(&"x".repeat(200_000));
    big_log.push('\n');
    big_log.push_str("TAILMARKER_END final line\n");
    ws.write_doc("huge.log", &big_log);

    let idx = ws.run(&["index"]);
    assert!(idx.status.success(), "stderr: {}", stderr_str(&idx));

    assert!(stdout_str(&ws.run(&["HEADMARKER_START"])).contains("huge.log"));
    assert!(stdout_str(&ws.run(&["TAILMARKER_END"])).contains("huge.log"));
}

#[test]
fn storage_path_as_regular_file_fails_cleanly() {
    let ws = TempWorkspace::new("storage-file");
    ws.write_doc("a.txt", "abc");
    fs::write(ws.storage(), "not a dir").unwrap();

    let s = ws.run(&["abc"]);
    assert!(!s.status.success());
    assert!(!stderr_str(&s).is_empty());

    let idx = ws.run(&["index"]);
    assert!(!idx.status.success());
    assert!(!stderr_str(&idx).is_empty());
}

#[test]
fn error_when_no_index_yet() {
    let ws = TempWorkspace::new("no-index");
    let res = ws.run(&["anything"]);
    assert!(!res.status.success());
    assert!(stderr_str(&res).contains("no index yet"));
}

#[test]
fn deep_nesting_does_not_stack_overflow() {
    let ws = TempWorkspace::new("deep-nest");
    let mut cur = ws.docs();
    fs::create_dir_all(&cur).unwrap();
    for i in 0..100 {
        cur = cur.join(format!("d{i}"));
    }
    // Windows MAX_PATH may fail creating very deep paths without \\?\ prefix;
    // ignore OS error if path limit reached.
    if fs::create_dir_all(&cur).is_ok() {
        let _ = fs::write(cur.join("leaf.txt"), "deepestleaftoken");
        let res = ws.run(&["index"]);
        assert!(res.status.success() || !stderr_str(&res).is_empty());
    }
}

#[test]
fn path_traversal_or_symlink_target_not_indexed() {
    let ws = TempWorkspace::new("symlink-sec");
    let outside = ws.root.join("outside_secret");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("secret.txt"), "topsecretoutsidetoken").unwrap();
    ws.write_doc("inside.txt", "insidesafetoken");

    // Attempt symlink (may require privileges on Windows).
    let link = ws.docs().join("link_out");
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_dir(&outside, &link).is_ok();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, &link).is_ok();

    // Also try Windows junction via `cmd /c mklink /J` (works without admin!).
    #[cfg(windows)]
    let junctioned = if !linked {
        Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &link.to_string_lossy(),
                &outside.to_string_lossy(),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    } else {
        false
    };
    #[cfg(not(windows))]
    let junctioned = false;

    let _ = Path::new("");
    let idx = ws.run(&["index"]);
    assert!(idx.status.success(), "stderr: {}", stderr_str(&idx));
    assert!(stdout_str(&ws.run(&["insidesafetoken"])).contains("inside.txt"));

    if linked || junctioned {
        let leak = stdout_str(&ws.run(&["topsecretoutsidetoken"]));
        assert!(
            leak.contains("No matches found."),
            "BUG: link/junction escaped scan root and indexed secret! linked={linked} junctioned={junctioned} got: {leak}"
        );
    }
}

#[test]
fn unrelated_storage_is_preserved() {
    let w = TempWorkspace::new("foreign");
    w.write_doc("a.txt", "alpha");
    fs::create_dir(w.storage()).unwrap();
    let p = w.storage().join("personal.txt");
    fs::write(&p, "unchanged").unwrap();
    assert!(!w.run(&["index"]).status.success());
    assert_eq!(fs::read(p).unwrap(), b"unchanged");
}
#[test]
fn unrelated_building_is_preserved() {
    let w = TempWorkspace::new("foreignbuild");
    w.write_doc("a.txt", "alpha");
    fs::create_dir(w.building()).unwrap();
    let p = w.building().join("personal.txt");
    fs::write(&p, "unchanged").unwrap();
    assert!(w.run(&["index"]).status.success());
    assert_eq!(fs::read(p).unwrap(), b"unchanged");
}
#[test]
fn invalid_nested_rules_preserve_index() {
    let w = TempWorkspace::new("nestedinvalid");
    w.write_doc("a.txt", "alpha");
    assert!(w.run(&["index"]).status.success());
    w.write_doc("nested/b.txt", "beta");
    fs::write(w.docs().join("nested/.gistignore"), [255]).unwrap();
    assert!(!w.run(&["index"]).status.success());
    assert!(stdout_str(&w.run(&["alpha"])).contains("a.txt"));
}
#[test]
fn rule_overflow_stops_scan() {
    let w = TempWorkspace::new("overflow");
    w.write_doc("a.txt", "alpha");
    w.write_doc(".gistignore", &"skip\n".repeat(4097));
    assert!(!w.run(&["index"]).status.success());
    assert!(!w.storage().exists());
}
#[test]
fn busy_index_refuses_second_writer() {
    let w = TempWorkspace::new("busy");
    let lock = fs::File::create(w.root.join(".gistfind.lock")).unwrap();
    lock.lock().unwrap();
    w.write_doc("a.txt", "alpha");
    let out = w.run(&["index"]);
    assert!(!out.status.success() && stderr_str(&out).contains("Cannot lock"));
    assert!(!w.storage().exists());
}
#[test]
fn oversized_rule_refused() {
    let w = TempWorkspace::new("longrule");
    w.write_doc("a.txt", "alpha");
    w.write_doc(".gistignore", &"s".repeat(1025));
    assert!(!w.run(&["index"]).status.success());
}

#[test]
fn unrelated_file_inside_index_blocks_replacement() {
    let w = TempWorkspace::new("mixed");
    w.write_doc("a.txt", "alpha");
    assert!(w.run(&["index"]).status.success());
    let extra = w.storage().join("personal.txt");
    fs::write(&extra, "keep").unwrap();
    assert!(!w.run(&["index"]).status.success());
    assert_eq!(fs::read(extra).unwrap(), b"keep");
}
