//! CLI behavior: flags, scripts, piped input, exit codes and plain output.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Run the shell with an empty home directory, so no developer
/// `~/.grafilerc` or history file leaks into a test.
fn run(args: &[&str], stdin: Option<&str>) -> Output {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join("cli-empty-home");
    std::fs::create_dir_all(&home).expect("empty home");
    run_in(&home, args, stdin)
}

/// Run the shell with `home` as the home directory.
fn run_in(home: &Path, args: &[&str], stdin: Option<&str>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_grafile"));
    command
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("GRAFILE_HISTORY");
    if let Some(input) = stdin {
        command.stdin(Stdio::piped());
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn");
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(input.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("wait")
    } else {
        command.output().expect("output")
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn query_flag_executes_and_persists() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("cli.db");
    let db = db.to_str().expect("path");

    let created = run(&[db, "-c", "CREATE (:Person {name: 'alice'})"], None);
    assert!(created.status.success(), "{}", stderr(&created));
    assert_eq!(stdout(&created), "OK\n", "writes acknowledge without rows");

    let queried = run(&[db, "-c", "MATCH (n:Person) RETURN n.name AS name"], None);
    assert!(queried.status.success(), "{}", stderr(&queried));
    assert!(stdout(&queried).contains("alice"), "{}", stdout(&queried));
}

#[test]
fn syntax_errors_report_to_stderr_and_fail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("bad.db");
    let db = db.to_str().expect("path");
    let output = run(&[db, "-c", "MATCH (n RETURN n"], None);
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("error:"), "{message}");
    assert!(message.contains("Syntax"), "{message}");
}

#[test]
fn missing_script_files_are_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("script.db");
    let script = dir.path().join("nope.cypher");
    let output = run(
        &[db.to_str().expect("path"), script.to_str().expect("path")],
        None,
    );
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("cannot read script"), "{message}");
}

#[test]
fn script_files_run_every_statement() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("runner.db");
    let script = dir.path().join("setup.cypher");
    std::fs::write(
        &script,
        "CREATE (:Person {name: 'alice'});\nMATCH (n:Person) RETURN n.name AS name;\n",
    )
    .expect("write script");
    let output = run(
        &[db.to_str().expect("path"), script.to_str().expect("path")],
        None,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("alice"), "{}", stdout(&output));
}

#[test]
fn script_files_ignore_semicolons_inside_comments() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("comments.db");
    let script = dir.path().join("comments.cypher");
    std::fs::write(
        &script,
        "// MATCH (n) CALL { WITH n DETACH DELETE n } IN TRANSACTIONS OF 10000 ROWS;\n\
         CREATE (:Person {name: 'alice'});\n\
         /* block; comment; */\n\
         MATCH (n:Person) RETURN n.name AS name;\n",
    )
    .expect("write script");
    let output = run(
        &[db.to_str().expect("path"), script.to_str().expect("path")],
        None,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("alice"), "{}", stdout(&output));
}

#[test]
fn script_errors_name_the_failing_statement() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("failing.db");
    let script = dir.path().join("failing.cypher");
    std::fs::write(&script, "RETURN 1;\nMATCH (n RETURN n;\n").expect("write script");
    let output = run(
        &[db.to_str().expect("path"), script.to_str().expect("path")],
        None,
    );
    assert!(!output.status.success());
    let message = stderr(&output);
    assert!(message.contains("statement 2 failed"), "{message}");
    assert!(message.contains("Syntax"), "{message}");
}

#[test]
fn decimals_render_exactly_in_every_mode() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("decimal.db");
    let db = db.to_str().expect("path");
    let script = |mode: &str| {
        format!(".mode {mode}\nRETURN 1.50m AS a, [-0.5m, 2] AS b, {{c: 10m}} AS m;\n")
    };
    let expected = [
        // Quote mode writes literals that read back as the same decimals.
        ("quote", "1.50m,[-0.5m, 2],{c: 10m}"),
        ("json", r#"{"a":"1.50","b":["-0.5",2],"m":{"c":"10"}}"#),
        ("csv", r#"1.50,"[-0.5, 2]",{c: 10}"#),
    ];
    for (mode, line) in expected {
        let output = run(&[db], Some(&script(mode)));
        assert!(output.status.success(), "{}", stderr(&output));
        assert!(
            stdout(&output).contains(line),
            "{mode}: {}",
            stdout(&output)
        );
    }
    let output = run(
        &[
            db,
            "--param",
            "x=1.50m",
            "-c",
            "RETURN valueType($x) AS t, $x * 2 AS y",
        ],
        None,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("DECIMAL NOT NULL"),
        "{}",
        stdout(&output)
    );
    assert!(stdout(&output).contains("3.00"), "{}", stdout(&output));
}

#[test]
fn piped_input_is_executed_and_ansi_free() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("piped.db");
    let output = run(
        &[db.to_str().expect("path")],
        Some("RETURN 1 AS x;\n.quit\n"),
    );
    let text = stdout(&output);
    assert!(text.contains('x'), "{text}");
    assert!(
        !text.contains('\u{1b}'),
        "piped output must not carry ANSI escapes: {text:?}"
    );
    assert!(
        Path::new(db.as_path()).exists(),
        "the database is created on first use"
    );
}

#[test]
fn check_reports_a_clean_file_and_rebuilds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("check.db");
    let db_arg = db.to_str().expect("utf-8 path");
    let output = run(
        &[
            db_arg,
            "-c",
            "UNWIND range(1, 300) AS i CREATE (:N {v: i})-[:R]->(:M)",
        ],
        None,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    run(&[db_arg, "-c", "CREATE INDEX n_v FOR (n:N) ON (n.v)"], None);

    let output = run(&["check", db_arg], None);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).starts_with("0 findings:"),
        "{}",
        stdout(&output)
    );
    assert!(stdout(&output).contains("600 nodes, 300 edges"));

    let output = run(&["check", db_arg, "--rebuild"], None);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("rebuilt fragment store, node index `n_v`"),
        "{text}"
    );
    assert!(text.contains("0 findings:"), "{text}");
}

#[test]
fn check_exits_with_status_one_on_damage() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("damaged.db");
    let db_arg = db.to_str().expect("utf-8 path");
    run(
        &[
            db_arg,
            "-c",
            "UNWIND range(1, 2000) AS i CREATE (:N {v: i})",
        ],
        None,
    );
    // Flip a byte in the last page: its checksum no longer verifies.
    let mut bytes = std::fs::read(&db).expect("read");
    let last = bytes.len() - 100;
    bytes[last] ^= 0xFF;
    std::fs::write(&db, bytes).expect("write");

    let output = run(&["check", db_arg], None);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stdout(&output).contains("checksum"), "{}", stdout(&output));

    let output = run(&["check", "missing.db"], None);
    assert_eq!(output.status.code(), Some(1));
    assert!(stderr(&output).contains("cannot open `missing.db`"));
}

#[test]
fn backup_writes_a_checked_copy() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("live.db");
    let db_arg = db.to_str().expect("utf-8 path");
    let copy = dir.path().join("nested").join("copy.db");
    let copy_arg = copy.to_str().expect("utf-8 path");
    run(
        &[db_arg, "-c", "UNWIND range(1, 300) AS i CREATE (:N {v: i})"],
        None,
    );

    let output = run(&["backup", db_arg, copy_arg, "--timeout", "1000"], None);
    assert!(output.status.success(), "{}", stderr(&output));

    let output = run(&["check", copy_arg], None);
    assert!(
        stdout(&output).contains("0 findings:"),
        "{}",
        stdout(&output)
    );
    let output = run(&[copy_arg, "-c", "MATCH (n:N) RETURN sum(n.v) AS s"], None);
    assert!(stdout(&output).contains("45150"), "{}", stdout(&output));

    let dot_copy = dir.path().join("dot.db");
    let script = format!(".backup\n.backup {}\n", dot_copy.display());
    let output = run(&[db_arg], Some(&script));
    assert!(
        stdout(&output).contains("usage: .backup FILE"),
        "{}",
        stdout(&output)
    );
    assert_eq!(std::fs::read(&dot_copy).ok(), std::fs::read(&db).ok());

    let output = run(&["backup", db_arg], None);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("usage: grafile backup"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn backup_rejects_bad_arguments() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("args.db");
    let db_arg = db.to_str().expect("utf-8 path");
    let copy = dir.path().join("args-copy.db");
    let copy_arg = copy.to_str().expect("utf-8 path");
    let missing = dir.path().join("missing.db");
    let missing_arg = missing.to_str().expect("utf-8 path");
    run(&[db_arg, "-c", "CREATE (:N)"], None);

    for (args, expected) in [
        (
            vec!["backup", db_arg, copy_arg, "--timeout", "soon"],
            "expected milliseconds, got `soon`",
        ),
        (
            vec!["backup", db_arg, copy_arg, "--timeout"],
            "usage: grafile backup",
        ),
        (
            vec!["backup", db_arg, copy_arg, "extra.db"],
            "unexpected argument `extra.db`",
        ),
        (vec!["backup", missing_arg, copy_arg], "cannot open"),
    ] {
        let output = run(&args, None);

        assert!(!output.status.success(), "{args:?}");
        assert!(
            stderr(&output).contains(expected),
            "{args:?}: {}",
            stderr(&output)
        );
    }
    assert!(!copy.exists());
    assert!(!missing.exists(), "backup must not create its source");
}

#[test]
fn dot_backup_works_read_only_and_survives_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("dot-ro.db");
    let db_arg = db.to_str().expect("utf-8 path");
    let copy = dir.path().join("dot-ro-copy.db");
    run(&[db_arg, "-c", "CREATE (:N)"], None);
    let script = format!(
        ".backup {}\n.backup {}\nRETURN 41 + 1 AS answer;\n",
        db.display(),
        copy.display()
    );

    let output = run(&["--readonly", db_arg], Some(&script));

    assert!(
        stderr(&output).contains("onto itself"),
        "{}",
        stderr(&output)
    );
    assert!(stdout(&output).contains("42"), "{}", stdout(&output));
    assert_eq!(std::fs::read(&copy).ok(), std::fs::read(&db).ok());
}

#[test]
fn readonly_sessions_read_but_never_write_or_create() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("ro.db");
    let path = db.to_str().expect("path");
    assert!(
        run(&[path, "-c", "CREATE (:Person)"], None)
            .status
            .success()
    );
    let read = run(
        &["--readonly", path, "-c", "MATCH (n) RETURN count(n) AS c"],
        None,
    );
    assert!(read.status.success(), "{}", stderr(&read));
    assert!(stdout(&read).contains('1'), "{}", stdout(&read));
    let write = run(&["--readonly", path, "-c", "CREATE (:Person)"], None);
    assert!(!write.status.success());
    assert!(stderr(&write).contains("ReadOnly"), "{}", stderr(&write));
    let missing = dir.path().join("missing.db");
    let open = run(&["--readonly", missing.to_str().expect("path")], None);
    assert!(!open.status.success());
    assert!(!missing.exists(), "--readonly never creates a file");
}

#[test]
fn startup_file_and_params_shape_every_mode() {
    let home = tempfile::tempdir().expect("home");
    std::fs::write(
        home.path().join(".grafilerc"),
        ".mode csv\n.param set greeting 'hi'\n.bogus\n",
    )
    .expect("rc");
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("rc.db");
    let path = db.to_str().expect("path");
    let query = "RETURN $greeting AS g";
    let output = run_in(home.path(), &[path, "-c", query], None);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "g\r\nhi\r\n");
    assert!(
        stderr(&output).contains(".grafilerc:3"),
        "{}",
        stderr(&output)
    );
    let skipped = run_in(home.path(), &["--no-init", path, "-c", query], None);
    assert!(!skipped.status.success());
    assert!(
        stderr(&skipped).contains("greeting"),
        "{}",
        stderr(&skipped)
    );
    let other = dir.path().join("other.rc");
    std::fs::write(&other, ".param set greeting 'yo'\n").expect("other rc");
    let replaced = run_in(
        home.path(),
        &["--init", other.to_str().expect("path"), path, "-c", query],
        None,
    );
    assert!(stdout(&replaced).contains("yo"), "{}", stdout(&replaced));
    assert!(
        !stdout(&replaced).contains("g\r\nyo"),
        "the rc's .mode csv is replaced"
    );
    let flagged = run(
        &[
            path,
            "--param",
            "x=41",
            "-p",
            "y=$x + 1",
            "-c",
            "RETURN $y AS y",
        ],
        None,
    );
    assert!(stdout(&flagged).contains("42"), "{}", stdout(&flagged));
}

#[test]
fn scripts_mix_dot_commands_and_keep_no_piped_history() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("mixed.db");
    let script = dir.path().join("mixed.cypher");
    std::fs::write(&script, ".mode csv\nRETURN 1 AS a;\n").expect("script");
    let output = run(
        &[db.to_str().expect("path"), script.to_str().expect("path")],
        None,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), "a\r\n1\r\n");
    let history = dir.path().join("history");
    let mut command = Command::new(env!("CARGO_BIN_EXE_grafile"));
    let piped = command
        .arg(db.to_str().expect("path"))
        .env("GRAFILE_HISTORY", &history)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    piped
        .stdin
        .as_ref()
        .expect("stdin")
        .write_all(b"RETURN 1;\n.quit\n")
        .expect("write");
    assert!(piped.wait_with_output().expect("wait").status.success());
    assert!(!history.exists(), "piped sessions keep no history");
}

#[test]
fn dot_lines_inside_strings_and_comments_stay_cypher() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("literals.db");
    let script = dir.path().join("literals.cypher");
    std::fs::write(
        &script,
        "RETURN 'a;\n.headers off\n' AS x;\nRETURN 1 AS y /* note;\n.quit\n*/;\nRETURN 2 AS z;\n",
    )
    .expect("write script");
    let output = run(
        &[db.to_str().expect("path"), script.to_str().expect("path")],
        None,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains(".headers off"), "{text}");
    assert!(text.contains("| z |"), "{text}");
}

#[test]
fn piped_input_waits_for_the_end_of_a_string() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("piped.db");
    let output = run(
        &[db.to_str().expect("path")],
        Some("RETURN 'a;\nb' AS x;\nRETURN \"c\n\nd\" AS y;\n"),
    );
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("| a; |"), "{text}");
    assert!(text.contains("| c |"), "{text}");
}

#[test]
fn parameters_cannot_smuggle_in_writes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("params.db");
    let db = db.to_str().expect("path");
    let output = run(
        &[
            db,
            "-p",
            "x=1 AS a UNION CREATE (:Hacked) RETURN 2 AS a",
            "-c",
            "RETURN $x",
        ],
        None,
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("exactly one value"),
        "{}",
        stderr(&output)
    );
    let output = run(&[db, "-c", "MATCH (n) RETURN count(n) AS c"], None);
    assert!(stdout(&output).contains("| 0 |"), "{}", stdout(&output));
}

#[test]
fn quote_mode_writes_cypher_that_reads_back_the_same_values() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("quote.db");
    let db = db.to_str().expect("path");
    let quote = |expression: &str| {
        let output = run(
            &[db],
            Some(&format!(".mode quote\nRETURN {expression} AS v;\n")),
        );
        assert!(output.status.success(), "{}", stderr(&output));
        let text = stdout(&output);
        text.lines().last().expect("a row").to_owned()
    };
    let source = r#"[date('2020-01-01'), localtime('10:00:00.5'), time('10:00+01:00'),
        localdatetime('2020-01-01T10:00'), datetime('2020-01-01T10:00[Europe/Paris]'),
        duration('P1M2DT3.5S'), point({x: 1, y: 2}), point({latitude: 1, longitude: 2}),
        'it\'s \\ "q"\n\ttab', {`a b`: 1, match: 2, `x``y`: [null, true]},
        0.0 / 0.0, 1.0 / 0, -1.0 / 0, 0.1 + 0.2, 1.50m, -7]"#;
    let quoted = quote(source);
    assert!(
        quoted.starts_with("[date('2020-01-01'), localtime("),
        "{quoted}"
    );
    assert_eq!(quote(&quoted), quoted);
}

/// What a piped session printed after switching to `mode`, past the banner
/// and setting notes.
fn after_mode(output: &Output, mode: &str) -> String {
    let printed = stdout(output);
    let note = format!("mode: {mode}\n");
    match printed.split_once(&note) {
        Some((_, rest)) => rest.to_owned(),
        None => panic!("no `{note}` in {printed:?}"),
    }
}

/// Row-per-line modes print rows as the query produces them: the same text
/// as before, rows ahead of a failure still reach stdout, and writes still
/// acknowledge with `OK`.
#[test]
fn row_modes_stream_their_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("stream.db");
    let db = db.to_str().expect("path");
    let query = "UNWIND range(1, 3) AS x RETURN x, 'v' + toString(x) AS v;\n";
    let expected = [
        ("csv", "x,v\r\n1,v1\r\n2,v2\r\n3,v3\r\n"),
        ("list", "x|v\n1|v1\n2|v2\n3|v3\n"),
        ("tabs", "x\tv\n1\tv1\n2\tv2\n3\tv3\n"),
        ("quote", "1,'v1'\n2,'v2'\n3,'v3'\n"),
        (
            "json",
            "{\"x\":1,\"v\":\"v1\"}\n{\"x\":2,\"v\":\"v2\"}\n{\"x\":3,\"v\":\"v3\"}\n",
        ),
        ("line", "x: 1\nv: v1\n\nx: 2\nv: v2\n\nx: 3\nv: v3\n"),
    ];
    for (mode, text) in expected {
        let output = run(&[db], Some(&format!(".headers on\n.mode {mode}\n{query}")));
        assert!(output.status.success(), "{}", stderr(&output));
        assert_eq!(after_mode(&output, mode), text, "{mode}");
    }

    let failing = run(
        &[db],
        Some(".mode list\nUNWIND [1, 2, 0] AS x RETURN 10 / x AS y;\n"),
    );
    assert_eq!(
        after_mode(&failing, "list"),
        "y\n10\n5\n",
        "rows before the failure print"
    );
    assert!(
        stderr(&failing).contains("/ by zero"),
        "{}",
        stderr(&failing)
    );

    let created = run(&[db], Some(".mode csv\nCREATE (:Streamed);\n"));
    assert!(created.status.success(), "{}", stderr(&created));
    assert_eq!(after_mode(&created, "csv"), "OK\n");
}
