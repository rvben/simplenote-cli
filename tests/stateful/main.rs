//! Runs the real binary against a fake service that keeps what it is sent, and
//! checks the stored notes after each command.

mod twin;

use serde_json::{Value, json};
use std::{
    io::Write,
    process::{Command, Output, Stdio},
};
use twin::{TOKEN, Twin};

struct Cli {
    twin: Twin,
    home: tempfile::TempDir,
}

impl Cli {
    /// A signed-in CLI with isolated configuration and no inherited environment.
    fn signed_in() -> Self {
        let cli = Self {
            twin: Twin::start(),
            home: tempfile::tempdir().unwrap(),
        };
        let mut child = cli
            .command(&["auth", "login", "--code-stdin"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"test@example.com:abc123\n")
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            simplenote_cli::auth::read(&cli.home.path().join("config")).unwrap(),
            TOKEN
        );
        cli
    }
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_simplenote-cli"));
        command.env_clear();
        // Windows cannot open sockets without it.
        if let Some(root) = std::env::var_os("SystemRoot") {
            command.env("SystemRoot", root);
        }
        for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"] {
            command.env(name, &self.twin.proxy);
        }
        command
            .env("NO_PROXY", "")
            .env("SSL_CERT_FILE", self.twin.ca.path())
            .env("HOME", self.home.path())
            .env("TMPDIR", self.home.path())
            .env("SIMPLENOTE_CONFIG_DIR", self.home.path().join("config"))
            .args(args);
        command
    }
    fn run(&self, args: &[&str]) -> Output {
        let output = self.command(args).stdin(Stdio::null()).output().unwrap();
        self.assert_understood();
        output
    }
    fn assert_understood(&self) {
        let violations = self.twin.store.lock().unwrap().violations.clone();
        assert!(violations.is_empty(), "{violations:?}");
    }
    fn json(&self, args: &[&str]) -> Value {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }
    fn fails(&self, args: &[&str], kind: &str) {
        let output = self.run(args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["kind"], kind, "{args:?}: {error}");
    }
    fn seed(&self, id: &str, record: Value) {
        self.twin.store.lock().unwrap().write(id, record);
    }
    fn note(&self, id: &str) -> Value {
        self.twin.store.lock().unwrap().current(id)
    }
    fn snapshot(&self) -> Vec<(String, Vec<Value>)> {
        self.twin.store.lock().unwrap().snapshot()
    }
    fn file(&self, content: &str) -> String {
        let path = self.home.path().join("input.md");
        std::fs::write(&path, content).unwrap();
        path.to_str().unwrap().into()
    }
}

/// A note with every optional property away from its default.
fn decorated(content: &str) -> Value {
    json!({"content": content, "tags": ["Work", "ideas"],
        "systemTags": ["markdown", "pinned", "future-flag"], "deleted": false,
        "creationDate": 100, "modificationDate": 200,
        "publishURL": "published", "shareURL": "shared", "futureField": {"keep": true}})
}

/// The stored note is `before` with only `changes` and a newer modification date.
fn assert_changed(cli: &Cli, id: &str, before: &Value, changes: Value) {
    let after = cli.note(id);
    // Whole seconds: two writes can share one, but neither keeps the seeded 200.
    let modified = after["modificationDate"].as_u64();
    assert!(
        modified > Some(200) && modified >= before["modificationDate"].as_u64(),
        "{after}"
    );
    let mut expected = before.clone();
    for (key, value) in changes.as_object().unwrap() {
        expected[key] = value.clone();
    }
    expected["modificationDate"] = after["modificationDate"].clone();
    assert_eq!(after, expected);
}

#[test]
fn writes_change_only_what_the_command_names() {
    let cli = Cli::signed_in();

    let file = cli.file("Shopping\n\nmilk\n");
    let created = cli.json(&[
        "notes", "create", "--file", &file, "--tag", "Home", "--tag", "home", "--tag", "errand",
    ]);
    let id = created["id"].as_str().unwrap();
    let stored = cli.note(id);
    assert_eq!(stored["content"], "Shopping\n\nmilk\n");
    assert_eq!(stored["tags"], json!(["Home", "errand"]));
    assert_eq!(stored["systemTags"], json!(["markdown"]));
    assert_eq!(stored["deleted"], false);
    assert!(stored["creationDate"].as_u64().unwrap() > 0);

    cli.seed("abc", decorated("original\n"));
    let file = cli.file("replaced\n");
    let update = ["notes", "update", "abc", "--file", &file, "--base-version"];
    let before = cli.snapshot();
    cli.json(&[&update[..], &["1", "--dry-run"]].concat());
    assert_eq!(cli.snapshot(), before);
    let original = cli.note("abc");
    cli.json(&[&update[..], &["1"]].concat());
    assert_changed(&cli, "abc", &original, json!({"content": "replaced\n"}));

    // Version 1 is now stale.
    let before = cli.snapshot();
    cli.fails(&[&update[..], &["1"]].concat(), "conflict");
    assert_eq!(cli.snapshot(), before);

    let trash = ["notes", "trash", "abc", "--base-version", "2"];
    cli.fails(&trash, "confirmation_required");
    cli.json(&[&trash[..], &["--dry-run"]].concat());
    assert_eq!(cli.snapshot(), before);
    let original = cli.note("abc");
    cli.json(&[&trash[..], &["--yes"]].concat());
    assert_changed(&cli, "abc", &original, json!({"deleted": true}));

    let before = cli.snapshot();
    cli.fails(&[&update[..], &["3"]].concat(), "usage");
    let restore = ["notes", "restore", "abc", "--base-version", "3"];
    cli.json(&[&restore[..], &["--dry-run"]].concat());
    assert_eq!(cli.snapshot(), before);
    let original = cli.note("abc");
    cli.json(&restore);
    assert_changed(&cli, "abc", &original, json!({"deleted": false}));

    // Older clients store the trash flag as a number or a string.
    for (id, flag) in [("one", json!(1)), ("text", json!("true"))] {
        let mut legacy = decorated("legacy\n");
        legacy["deleted"] = flag;
        cli.seed(id, legacy);
        let before = cli.snapshot();
        cli.fails(
            &[
                "notes",
                "update",
                id,
                "--file",
                &file,
                "--base-version",
                "1",
            ],
            "usage",
        );
        assert_eq!(cli.snapshot(), before);
    }
}

#[test]
fn reads_across_pages_return_every_note_and_version_once() {
    let cli = Cli::signed_in();
    let ids = ["n1", "n2", "n3", "n4", "n5", "n6", "n7"];
    for (i, id) in ids.iter().enumerate() {
        let mut note = decorated(&format!("Title {id}\n\nneedle {i}\n"));
        note["deleted"] = json!(i == 2);
        cli.seed(id, note);
    }
    let live = ["n1", "n2", "n4", "n5", "n6", "n7"];

    for command in [&["notes", "list"][..], &["notes", "search", "NEEDLE"]] {
        let mut seen = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..ids.len() {
            let mut args = [command, &["--limit", "3", "--tag", "work"]].concat();
            if let Some(cursor) = &cursor {
                args.extend(["--cursor", cursor]);
            }
            let page = cli.json(&args);
            let items = page["items"].as_array().unwrap();
            assert!(items.len() <= 3, "{page}");
            seen.extend(items.iter().map(|n| n["id"].as_str().unwrap().to_owned()));
            cursor = page["next_cursor"].as_str().map(str::to_owned);
            if cursor.is_none() {
                break;
            }
        }
        assert_eq!(seen, live, "{command:?}");
    }

    for i in 2..=5 {
        cli.seed("n1", decorated(&format!("revision {i}\n")));
    }
    let mut versions = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..5 {
        let mut args = vec!["notes", "history", "n1", "--limit", "2"];
        args.extend(["--fields", "content"]);
        if let Some(cursor) = &cursor {
            args.extend(["--cursor", cursor]);
        }
        let page = cli.json(&args);
        for item in page["items"].as_array().unwrap() {
            versions.push(item["version"].as_u64().unwrap());
        }
        cursor = page["next_cursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    assert_eq!(versions, [5, 4, 3, 2, 1]);

    let directory = cli.home.path().join("export");
    let result = cli.json(&["export", "--directory", directory.to_str().unwrap()]);
    assert_eq!(result["exported"], ids.len());
    let mut exported: Vec<(String, Value)> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| {
            let raw = std::fs::read(entry.unwrap().path()).unwrap();
            let note: Value = serde_json::from_slice(&raw).unwrap();
            (note["id"].as_str().unwrap().into(), note["raw"].clone())
        })
        .collect();
    exported.sort_by(|a, b| a.0.cmp(&b.0));
    let stored: Vec<(String, Value)> = ids.iter().map(|id| ((*id).into(), cli.note(id))).collect();
    assert_eq!(exported, stored);
}

/// `notes edit` requires a terminal, so give the binary a pseudo terminal.
#[cfg(unix)]
fn run_in_terminal(cli: &Cli, args: &[&str], script: &str) -> Output {
    use std::{fs::File, io::Read, os::fd::FromRawFd};
    let (mut leader, mut follower) = (0, 0);
    // Both descriptors are owned by the `File`s built from them.
    let (mut leader, follower) = unsafe {
        assert_eq!(
            libc::openpty(
                &mut leader,
                &mut follower,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ),
            0
        );
        (File::from_raw_fd(leader), File::from_raw_fd(follower))
    };
    let editor = cli.home.path().join("editor.sh");
    std::fs::write(&editor, script).unwrap();
    let mut command = cli.command(args);
    command
        .env("VISUAL", format!("/bin/sh '{}'", editor.display()))
        .stdin(follower.try_clone().unwrap())
        .stderr(follower)
        .stdout(Stdio::piped());
    let child = command.spawn().unwrap();
    // Releases the parent's follower descriptors so the leader sees the end.
    drop(command);
    let terminal = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        // Linux reports the closed follower as an error after the data.
        let _ = leader.read_to_end(&mut bytes);
        bytes
    });
    let mut output = child.wait_with_output().unwrap();
    output.stderr = terminal.join().unwrap();
    cli.assert_understood();
    output
}

#[cfg(unix)]
#[test]
fn edit_saves_against_the_version_the_editor_opened() {
    let cli = Cli::signed_in();
    cli.seed("abc", decorated("original\n"));
    let edit = "printf 'edited\\n' > \"$1\"\n";

    let before = cli.snapshot();
    let output = run_in_terminal(&cli, &["notes", "edit", "abc", "--dry-run"], edit);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(cli.snapshot(), before);

    let original = cli.note("abc");
    let output = run_in_terminal(&cli, &["notes", "edit", "abc"], edit);
    assert!(output.status.success(), "{output:?}");
    assert_changed(&cli, "abc", &original, json!({"content": "edited\n"}));

    // Another client saves while the editor is open.
    cli.seed("abc", decorated("opened\n"));
    cli.twin
        .store
        .lock()
        .unwrap()
        .race_after_next_read("abc", json!({"content": "their work\n"}));
    let output = run_in_terminal(&cli, &["notes", "edit", "abc"], edit);
    assert!(!output.status.success(), "{output:?}");
    let mut expected = decorated("opened\n");
    expected["content"] = json!("their work\n");
    assert_eq!(cli.note("abc"), expected);
}
