// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! Command-line shell end to end: --execute, piped scripts, dot-commands,
//! error spans, and reopening a database file.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn kestrel() -> Command {
    Command::new(env!("CARGO_BIN_EXE_kestrel"))
}

fn temp_db(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("kestrel-cli-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join("cli.kdb")
}

#[allow(clippy::zombie_processes)]
fn run(args: &[&str], stdin: Option<&str>) -> Output {
    let mut cmd = kestrel();
    cmd.args(args);
    if let Some(input) = stdin {
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("spawn kestrel");
        use std::io::Write;
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("write stdin");
        return child.wait_with_output().expect("wait");
    }
    cmd.output().expect("run kestrel")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn execute_flag_runs_statements_and_persists() {
    let path = temp_db("execute");
    let out = run(
        &[
            path.to_str().unwrap(),
            "--execute",
            "CREATE TABLE t (id INT PRIMARY KEY, name TEXT); \
             INSERT INTO t VALUES (1, 'one'), (2, 'two'); \
             SELECT name FROM t ORDER BY id;",
        ],
        None,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("CREATE TABLE"), "{text}");
    assert!(text.contains("2 row(s) affected"), "{text}");
    assert!(text.contains("one"), "{text}");
    let out = run(
        &[
            path.to_str().unwrap(),
            "--execute",
            "SELECT COUNT(*) FROM t",
        ],
        None,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("2"), "{}", stdout(&out));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn piped_script_supports_dot_commands_and_multi_line_sql() {
    let out = run(
        &[],
        Some(
            ".mode csv\n\
             .timer off\n\
             CREATE TABLE t (a INT, b TEXT);\n\
             INSERT INTO t\n\
               VALUES (1, 'x'),\n\
                      (2, 'y');\n\
             SELECT a, b FROM t ORDER BY a;\n\
             .tables\n\
             .schema\n",
        ),
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("mode: csv"), "{text}");
    assert!(text.contains("timer: off"), "{text}");
    assert!(text.contains("a,b"), "{text}");
    assert!(text.contains("1,x"), "{text}");
    assert!(text.contains("2,y"), "{text}");
    assert!(text.contains("t"), "{text}");
    assert!(text.contains("CREATE TABLE t"), "{text}");
}

#[test]
fn error_output_points_at_the_span() {
    let out = run(
        &[],
        Some("CREATE TABLE t (a INT);\nSELECT missing FROM t;\n"),
    );
    assert!(!out.status.success());
    let err = stderr(&out);
    assert!(err.contains("resolution error"), "{err}");
    assert!(err.contains("column 'missing' does not exist"), "{err}");
    assert!(err.contains("^"), "{err}");
}

#[test]
fn version_and_help_flags() {
    let out = run(&["--version"], None);
    assert!(out.status.success());
    assert!(stdout(&out).contains("kestrel 1.0.0"), "{}", stdout(&out));
    let out = run(&["--help"], None);
    assert!(out.status.success());
    assert!(stdout(&out).contains(".open FILE"), "{}", stdout(&out));
}

#[test]
fn unknown_option_fails_with_usage() {
    let out = run(&["--nope"], None);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("unknown option"), "{}", stderr(&out));
}

#[test]
fn open_command_switches_database() {
    let first = temp_db("open-a");
    let second = temp_db("open-b");
    let script = format!(
        ".open {}\nCREATE TABLE a (x INT);\n.open {}\nCREATE TABLE b (y INT);\n.tables\n",
        first.display(),
        second.display()
    );
    let out = run(&[], Some(&script));
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("b"), "{text}");
    assert!(!text.contains("a\n"), "{text}");
    let out = run(&[first.to_str().unwrap(), "--execute", ".tables"], None);
    assert!(stdout(&out).contains('a'), "{}", stdout(&out));
    let _ = std::fs::remove_dir_all(first.parent().unwrap());
    let _ = std::fs::remove_dir_all(second.parent().unwrap());
}

#[test]
fn indexes_and_modes_render() {
    let out = run(
        &[],
        Some(
            "CREATE TABLE t (a INT PRIMARY KEY, b INT);\n\
             CREATE INDEX t_b ON t (b);\n\
             .indexes\n\
             .mode lines\n\
             INSERT INTO t VALUES (1, 2);\n\
             SELECT * FROM t;\n\
             .mode csv\n\
             SELECT * FROM t;\n",
        ),
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("t_pkey"), "{text}");
    assert!(text.contains("primary key"), "{text}");
    assert!(text.contains("t_b"), "{text}");
    assert!(text.contains("secondary"), "{text}");
    assert!(text.contains("a = 1"), "{text}");
    assert!(text.contains("1,2"), "{text}");
}

#[test]
fn invalid_sql_does_not_corrupt_the_file() {
    let path = temp_db("invalid");
    let out = run(
        &[
            path.to_str().unwrap(),
            "--execute",
            "CREATE TABLE t (a INT PRIMARY KEY); INSERT INTO t VALUES (1);",
        ],
        None,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    let out = run(
        &[
            path.to_str().unwrap(),
            "--execute",
            "INSERT INTO t VALUES (1)",
        ],
        None,
    );
    assert!(!out.status.success());
    assert!(stderr(&out).contains("duplicate key"), "{}", stderr(&out));
    let out = run(
        &[
            path.to_str().unwrap(),
            "--execute",
            "SELECT COUNT(*) FROM t",
        ],
        None,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("1"), "{}", stdout(&out));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}

#[test]
fn help_lists_every_dot_command() {
    let out = run(&[], Some(".help\n"));
    assert!(out.status.success());
    let text = stdout(&out);
    for cmd in [
        ".open FILE",
        ".schema",
        ".tables",
        ".indexes",
        ".mode table|lines|csv",
        ".timer on|off",
        ".quit",
    ] {
        assert!(text.contains(cmd), "missing {cmd} in:\n{text}");
    }
}

#[test]
fn path_argument_opens_the_file() {
    let path: &Path = &temp_db("path");
    let out = run(
        &[
            path.to_str().unwrap(),
            "--execute",
            "CREATE TABLE t (a INT); INSERT INTO t VALUES (1); SELECT a FROM t;",
        ],
        None,
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("1"), "{}", stdout(&out));
    let _ = std::fs::remove_dir_all(path.parent().unwrap());
}
