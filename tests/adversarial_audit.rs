use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_GistFind")
}

struct Sandbox {
    root: PathBuf,
}

impl Sandbox {
    fn new(name: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "gistfind-adv-{name}-{}-{nonce}",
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

    #[cfg(windows)]
    fn building(&self) -> PathBuf {
        self.root.join("storage_data.building")
    }

    fn write_doc(&self, rel: &str, bytes: &[u8]) {
        let p = self.docs().join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, bytes).unwrap();
    }

    fn run_timeout(
        &self,
        args: &[&str],
        stdin_bytes: Option<&[u8]>,
        timeout: Duration,
    ) -> (bool, Option<i32>, String, String) {
        let mut cmd = Command::new(bin_path());
        cmd.current_dir(&self.root)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if stdin_bytes.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn().unwrap();
        if let Some(data) = stdin_bytes {
            let _ = child.stdin.as_mut().unwrap().write_all(data);
            drop(child.stdin.take());
        }

        let start = Instant::now();
        loop {
            match child.try_wait().unwrap() {
                Some(_) => {
                    let out = child.wait_with_output().unwrap();
                    return (
                        false,
                        out.status.code(),
                        String::from_utf8_lossy(&out.stdout).into_owned(),
                        String::from_utf8_lossy(&out.stderr).into_owned(),
                    );
                }
                None if start.elapsed() >= timeout => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return (true, None, String::new(), "TIMEOUT".to_string());
                }
                None => std::thread::sleep(Duration::from_millis(25)),
            }
        }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn adv_empty_directory_and_empty_files() {
    let sb = Sandbox::new("empty");
    fs::create_dir_all(sb.docs()).unwrap();
    let (to, code, _out, err) = sb.run_timeout(&["index"], None, Duration::from_secs(15));
    assert!(!to, "hung on empty dir");
    assert_ne!(code, Some(0));
    assert!(err.contains("no supported files"));

    // Only empty supported files
    sb.write_doc("empty.txt", b"");
    sb.write_doc("empty.md", b"");
    sb.write_doc("empty.log", b"");
    let (to, code, out, err) = sb.run_timeout(&["index"], None, Duration::from_secs(15));
    assert!(!to, "hung on empty files");
    assert_eq!(code, Some(0), "err: {err}");
    assert!(
        out.contains("Indexed 3 files (3 documents), 0 errors"),
        "out: {out}"
    );
}

#[test]
fn adv_binary_and_invalid_utf8_files() {
    let sb = Sandbox::new("binary-utf8");
    let mut junk = vec![0xFFu8; 200_000];
    junk[0] = 0x00;
    junk[100_000] = b'\n';
    sb.write_doc("binary.txt", &junk);
    sb.write_doc("nulls.log", &vec![0u8; 50_000]);
    sb.write_doc("clean.txt", b"findablecleanword");

    let (to, code, out, err) = sb.run_timeout(&["index"], None, Duration::from_secs(30));
    assert!(!to, "hung on binary/invalid utf8 files");
    assert_eq!(code, Some(0), "err: {err}");
    assert!(out.contains("Indexed 3 files (3 documents)"), "out: {out}");

    let (to, code, out, _) = sb.run_timeout(&["findablecleanword"], None, Duration::from_secs(10));
    assert!(!to);
    assert_eq!(code, Some(0));
    assert!(out.contains("clean.txt"), "out: {out}");
}

#[test]
fn adv_same_filenames_in_different_dirs_and_unicode_spaces() {
    let sb = Sandbox::new("unicode-names");
    sb.write_doc("dir a/notes.txt", b"token_dir_a");
    sb.write_doc("dir b/notes.txt", b"token_dir_b");
    sb.write_doc(
        "папка с пробелами/привет мир.md",
        "token_cyrillic_file уникальноеслово".as_bytes(),
    );
    sb.write_doc("emoji_dir/📄 doc.txt", b"token_emoji_file");
    sb.write_doc("noext", b"token_no_extension");

    let (to, code, _out, err) = sb.run_timeout(&["index"], None, Duration::from_secs(15));
    assert!(!to);
    assert_eq!(code, Some(0), "err: {err}");

    for (q, expected) in [
        ("token_dir_a", "dir a"),
        ("token_dir_b", "dir b"),
        ("уникальноеслово", "привет мир.md"),
        ("token_emoji_file", "doc.txt"),
    ] {
        let (to, code, out, err) = sb.run_timeout(&[q], None, Duration::from_secs(10));
        assert!(!to);
        assert_eq!(code, Some(0), "query {q} err: {err}");
        assert!(
            out.contains(expected),
            "query {q} expected {expected}, got: {out}"
        );
    }

    let (_, _, out_noext, _) =
        sb.run_timeout(&["token_no_extension"], None, Duration::from_secs(10));
    assert!(out_noext.contains("No matches found."));
}

#[test]
fn adv_search_parser_attacks() {
    let sb = Sandbox::new("search-attacks");
    sb.write_doc(
        "sample.txt",
        "hello world foo bar rust tantivy 🚀".as_bytes(),
    );
    let (_, code, _, err) = sb.run_timeout(&["index"], None, Duration::from_secs(15));
    assert_eq!(code, Some(0), "err: {err}");

    let long_q = "a".repeat(10_000);
    let deep_parens = format!("{}hello{}", "(".repeat(60), ")".repeat(60));
    let wildcard_bomb = format!("{}z", "*a".repeat(12));
    let attacks = vec![
        "",
        " ",
        "a",
        "\"",
        "\"\"",
        "\"unclosed quote",
        "'''",
        "\\",
        "\\\\",
        "/",
        "*",
        "?",
        "***",
        "a~2",
        "a~100",
        "[a TO z]",
        "{a TO z}",
        "foo^100000",
        "foo^-5",
        "content:*",
        "nonexistentfield:hello",
        "path:sample.txt",
        "🚀",
        "hello 🚀",
        "AND OR NOT + - ( )",
        long_q.as_str(),
        deep_parens.as_str(),
        wildcard_bomb.as_str(),
    ];

    let mut failures = Vec::new();
    for q in attacks {
        let (to, code, _out, err) = sb.run_timeout(&[q], None, Duration::from_secs(10));
        if q.len() > 4096 {
            assert!(!to && code == Some(1) && err.contains("Query too long"));
            continue;
        }
        if to || code != Some(0) {
            let label: String = q.chars().take(40).collect();
            failures.push(format!(
                "query={label:?} timeout={to} code={code:?} err={err}"
            ));
        }
    }
    println!("SEARCH ATTACK FAILURES: {:?}", failures);
    assert!(failures.is_empty(), "search attacks failed: {failures:#?}");
}

#[test]
fn adv_repl_invalid_utf8_and_single_letter_aliases() {
    let sb = Sandbox::new("repl-attacks");
    sb.write_doc("doc.txt", b"i s h q hello");
    let (_, code, _, _) = sb.run_timeout(&["index"], None, Duration::from_secs(15));
    assert_eq!(code, Some(0));

    // Probe 1: Invalid UTF-8 on stdin must NOT crash REPL; subsequent commands must still run.
    let mut payload = vec![0xFF, 0xFE, b'\n'];
    payload.extend_from_slice(b"help\nquit\n");
    let (to, code, out, err) = sb.run_timeout(&[], Some(&payload), Duration::from_secs(10));
    assert!(!to);
    assert_eq!(code, Some(0), "REPL crashed on invalid UTF-8: err={err}");
    assert!(
        err.contains("not valid UTF-8"),
        "expected invalid UTF-8 message, got: {err}"
    );
    assert!(
        out.contains("Commands:"),
        "REPL did not continue after invalid UTF-8"
    );

    // Probe 2: Typing `i foo` in REPL must SEARCH, not trigger full re-index.
    let (to, code, out, err) = sb.run_timeout(&[], Some(b"i foo\nquit\n"), Duration::from_secs(15));
    assert!(!to);
    assert_eq!(code, Some(0), "err: {err}");
    assert!(
        !out.contains("Scanning:"),
        "REPL `i foo` unexpectedly triggered re-index! out={out}"
    );

    // Probe 3: `s foo`, `h foo`, `q foo` must not execute commands either.
    let (to, code, out, err) = sb.run_timeout(
        &[],
        Some(b"s foo\nh foo\nq foo\nquit\n"),
        Duration::from_secs(15),
    );
    assert!(!to);
    assert_eq!(code, Some(0), "err: {err}");
    assert!(
        !out.contains("Scan folder set to"),
        "REPL `s foo` executed scan! out={out}"
    );
}

#[test]
fn adv_windows_junction_at_building_path() {
    #[cfg(windows)]
    {
        let sb = Sandbox::new("junction-building");
        let victim = sb.root.join("victim_important_data");
        fs::create_dir_all(&victim).unwrap();
        let canary = victim.join("canary.txt");
        fs::write(&canary, "DO_NOT_DELETE_USER_DATA").unwrap();
        sb.write_doc("ok.txt", b"hellojunction");

        // Create NTFS junction: storage_data.building -> victim_important_data
        let mk = Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &sb.building().to_string_lossy(),
                &victim.to_string_lossy(),
            ])
            .output()
            .unwrap();
        if !mk.status.success() {
            println!(
                "SKIP: could not create junction: {}",
                String::from_utf8_lossy(&mk.stderr)
            );
            return;
        }

        let (to, code, out, err) = sb.run_timeout(&["index"], None, Duration::from_secs(15));
        let canary_exists = canary.exists();
        println!(
            "JUNCTION ATTACK AT .building: timeout={to} code={code:?} canary_exists={canary_exists} out={out} err={err}"
        );
        // Report finding clearly if bypassed!
        assert!(
            canary_exists,
            "CRITICAL BYPASS: junction target canary was DELETED!"
        );
        assert_ne!(
            code,
            Some(0),
            "BYPASS: GistFind followed/removed junction at storage_data.building!"
        );
    }
}

#[test]
fn adv_corrupt_index_files_handling() {
    let sb = Sandbox::new("corrupt-index");
    fs::create_dir_all(sb.storage()).unwrap();

    // Case 1: invalid JSON in meta.json
    fs::write(sb.storage().join("meta.json"), "{corrupt json").unwrap();
    let (to, code, _out, err) = sb.run_timeout(&["hello"], None, Duration::from_secs(10));
    assert!(!to);
    assert_ne!(code, Some(0));
    assert!(!err.is_empty());

    // Case 2: empty JSON object
    fs::write(sb.storage().join("meta.json"), "{}").unwrap();
    let (to, code, _out, err) = sb.run_timeout(&["hello"], None, Duration::from_secs(10));
    assert!(!to);
    assert_ne!(code, Some(0));
    assert!(!err.is_empty());

    // Case 3: real index with missing segment file
    fs::remove_dir_all(sb.storage()).unwrap();
    sb.write_doc("a.txt", b"missingsegmentword");
    assert_eq!(
        sb.run_timeout(&["index"], None, Duration::from_secs(15)).1,
        Some(0)
    );
    let mut deleted = false;
    for entry in fs::read_dir(sb.storage()).unwrap() {
        let p = entry.unwrap().path();
        if p.extension().and_then(|s| s.to_str()) == Some("store") {
            fs::remove_file(p).unwrap();
            deleted = true;
            break;
        }
    }
    assert!(deleted);
    let (to, code, _out, err) =
        sb.run_timeout(&["missingsegmentword"], None, Duration::from_secs(10));
    assert!(!to);
    assert_ne!(code, Some(0));
    assert!(
        !err.contains("\\\\?\\") && !err.contains("OpenReadError"),
        "raw internal error leaked to user: {err}"
    );
    assert!(
        err.contains("corrupted") || err.contains("rebuild"),
        "expected friendly error message, got: {err}"
    );
}

#[test]
fn adv_gistignore_case_and_nested_and_dos() {
    let sb = Sandbox::new("ignore-adv");
    // Case sensitivity on Windows
    let mut rules = String::from("SECRET.TXT\n");
    // Wildcard DoS pattern
    rules.push_str(&format!("{}z\n", "*a".repeat(200)));
    sb.write_doc(".gistignore", rules.as_bytes());
    sb.write_doc("secret.txt", b"secretlowercasetoken");
    sb.write_doc(&format!("{}.txt", "a".repeat(180)), b"dosfiletoken");
    // Nested .gistignore
    sb.write_doc("sub/.gistignore", b"nested_secret.txt\n");
    sb.write_doc("sub/nested_secret.txt", b"nestedsecrettoken");

    let start = Instant::now();
    let (to, code, _out, err) = sb.run_timeout(&["index"], None, Duration::from_secs(15));
    let elapsed = start.elapsed();
    assert!(!to, "DoS: wildcard pattern hung indexer!");
    assert_eq!(code, Some(0), "err: {err}");
    println!("IGNORE DOS ELAPSED: {:?}", elapsed);

    let (_, _, out_case, _) =
        sb.run_timeout(&["secretlowercasetoken"], None, Duration::from_secs(10));
    #[cfg(windows)]
    assert!(
        out_case.contains("No matches found."),
        "Windows .gistignore must be case-insensitive! got: {out_case}"
    );
    #[cfg(not(windows))]
    assert!(
        out_case.contains("secret.txt"),
        "Linux .gistignore must be case-sensitive! got: {out_case}"
    );

    let (_, _, out_nested, _) =
        sb.run_timeout(&["nestedsecrettoken"], None, Duration::from_secs(10));
    assert!(
        out_nested.contains("No matches found."),
        "nested sub/.gistignore must ignore sub/nested_secret.txt! got: {out_nested}"
    );
}

#[test]
fn adv_stale_previous_backup_indexed_on_self_scan() {
    let sb = Sandbox::new("stale-backup-self-scan");
    sb.write_doc("real.txt", b"realdocumentword");
    assert_eq!(
        sb.run_timeout(&["index"], None, Duration::from_secs(15)).1,
        Some(0)
    );

    // Simulate a leftover storage_data.previous-* directory
    let stale = sb.root.join("storage_data.previous-123-456");
    fs::create_dir_all(&stale).unwrap();
    fs::write(
        stale.join("meta.json"),
        "{\"marker\":\"stale_backup_json\"}",
    )
    .unwrap();

    let (to, code, out, err) = sb.run_timeout(
        &[],
        Some(b"scan .\nindex\nstale_backup_json\nquit\n"),
        Duration::from_secs(15),
    );
    assert!(!to);
    assert_eq!(code, Some(0), "err: {err}");
    assert!(
        !out.contains("storage_data.previous-"),
        "stale backup dir was self-indexed! out={out}"
    );
}

#[test]
fn adv_recovery_picks_newest_timestamp_even_if_corrupt() {
    let sb = Sandbox::new("recovery-timestamp");
    sb.write_doc("good.txt", b"validoldbackuptoken");
    assert_eq!(
        sb.run_timeout(&["index"], None, Duration::from_secs(15)).1,
        Some(0)
    );

    // Valid older backup
    let valid_old = sb.root.join("storage_data.previous-1-100");
    fs::rename(sb.storage(), &valid_old).unwrap();

    // Corrupt/empty NEWER backup
    let empty_new = sb.root.join("storage_data.previous-2-999999999");
    fs::create_dir_all(&empty_new).unwrap();

    let (to, code, out, err) =
        sb.run_timeout(&["validoldbackuptoken"], None, Duration::from_secs(15));
    assert!(!to);
    assert_eq!(
        code,
        Some(0),
        "recovery failed to skip empty newer backup: err={err}"
    );
    assert!(
        out.contains("good.txt"),
        "valid older backup was not restored! out={out}"
    );
}

#[test]
fn adv_file_modified_during_indexing_or_deleted_check() {
    let sb = Sandbox::new("concurrent-mod");
    for i in 0..50 {
        sb.write_doc(&format!("f{i}.txt"), format!("word{i} content").as_bytes());
    }
    let docs_dir = sb.docs();
    let mutator = std::thread::spawn(move || {
        for i in 0..50 {
            let p = docs_dir.join(format!("f{i}.txt"));
            let _ = fs::write(&p, format!("modified{i} content"));
            if i % 10 == 0 {
                let _ = fs::remove_file(&p);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    });

    let (to, code, out, err) = sb.run_timeout(&["index"], None, Duration::from_secs(20));
    mutator.join().unwrap();
    assert!(!to, "hung under concurrent modifications");
    println!("CONCURRENT MOD RESULT: code={code:?} out={out} err={err}");
}

#[test]
fn adv_unreadable_file_or_huge_file_name() {
    let sb = Sandbox::new("long-name");
    let long_name = format!("{}.txt", "x".repeat(200));
    sb.write_doc(&long_name, b"longfilenametoken");
    let (to, code, _out, err) = sb.run_timeout(&["index"], None, Duration::from_secs(15));
    assert!(!to);
    assert_eq!(code, Some(0), "err: {err}");
    let (_, _, out, _) = sb.run_timeout(&["longfilenametoken"], None, Duration::from_secs(10));
    assert!(out.contains("xxxx"), "out: {out}");
}

#[test]
fn adv_many_small_files_stress() {
    let sb = Sandbox::new("many-small");
    for i in 0..1_000 {
        sb.write_doc(
            &format!("bucket_{}/doc_{i:04}.txt", i % 10),
            format!("commonword unique_{i}").as_bytes(),
        );
    }
    let start = Instant::now();
    let (to, code, out, err) = sb.run_timeout(&["index"], None, Duration::from_secs(60));
    let elapsed = start.elapsed();
    assert!(!to, "hung on 1000 small files");
    assert_eq!(code, Some(0), "err: {err}");
    assert!(
        out.contains("Indexed 1000 files (1000 documents), 0 errors"),
        "out: {out}"
    );
    println!("1000 SMALL FILES INDEXED IN: {:?}", elapsed);
    let (_, _, sr, _) = sb.run_timeout(&["unique_777"], None, Duration::from_secs(10));
    assert!(sr.contains("doc_0777.txt"), "sr: {sr}");
}
