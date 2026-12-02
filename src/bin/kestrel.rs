// Copyright (c) 2026 Kristian Raymund A. Espedido
// SPDX-License-Identifier: Apache-2.0

//! `kestrel` command line shell.
//!
//! Runs a database file (or an in-memory database when no path is given),
//! evaluates dot-commands, and collects input until a statement is
//! terminated by a semicolon outside a string or comment.

use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use kestrel_sql::{Database, KestrelError, QueryResult, Session, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Table,
    Lines,
    Csv,
}

impl Mode {
    fn parse(word: &str) -> Option<Self> {
        match word.to_ascii_lowercase().as_str() {
            "table" => Some(Self::Table),
            "lines" => Some(Self::Lines),
            "csv" => Some(Self::Csv),
            _ => None,
        }
    }
}

struct Repl {
    db: Database,
    session: Session,
    path_label: String,
    mode: Mode,
    timer: bool,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut path: Option<PathBuf> = None;
    let mut execute: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--execute" | "-e" => {
                i += 1;
                match args.get(i) {
                    Some(sql) => execute = Some(sql.clone()),
                    None => {
                        eprintln!("error: --execute needs a SQL argument");
                        return ExitCode::from(2);
                    }
                }
            }
            "--help" | "-h" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            "--version" | "-V" => {
                println!("kestrel {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            other if other.starts_with('-') => {
                eprintln!("error: unknown option '{other}'");
                return ExitCode::from(2);
            }
            other => path = Some(PathBuf::from(other)),
        }
        i += 1;
    }

    let mut repl = match open_database(path) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e}");
            return ExitCode::from(1);
        }
    };

    if let Some(sql) = execute {
        return repl.run_script(&sql);
    }

    if !std::io::stdin().is_terminal() {
        let mut script = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut script) {
            eprintln!("error: cannot read standard input: {e}");
            return ExitCode::from(1);
        }
        return repl.run_script(&script);
    }

    println!("kestrel {} (Rust SQL engine)", env!("CARGO_PKG_VERSION"));
    println!("Open a database with .open FILE. Type .help for commands.");
    repl.loop_()
}

fn open_database(path: Option<PathBuf>) -> Result<Repl, KestrelError> {
    let label = match &path {
        Some(p) => p.display().to_string(),
        None => ":memory:".to_string(),
    };
    let db = Database::open(path.as_deref())?;
    Ok(Repl {
        db,
        session: Session::new(),
        path_label: label,
        mode: Mode::Table,
        timer: false,
    })
}

impl Repl {
    fn prompt(&self, continuation: bool) -> String {
        if continuation {
            format!("{} ...> ", self.path_label)
        } else {
            format!("{}> ", self.path_label)
        }
    }

    fn loop_(&mut self) -> ExitCode {
        let stdin = std::io::stdin();
        let mut buffer = String::new();
        loop {
            print!("{}", self.prompt(!buffer.is_empty()));
            let _ = std::io::stdout().flush();
            let mut line = String::new();
            match stdin.read_line(&mut line) {
                Ok(0) => {
                    println!();
                    return ExitCode::SUCCESS;
                }
                Ok(_) => {}
                Err(e) => {
                    eprintln!("error: cannot read standard input: {e}");
                    return ExitCode::from(1);
                }
            }
            let trimmed = line.trim();
            if buffer.is_empty() {
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(cmd) = trimmed.strip_prefix('.') {
                    match self.dot_command(cmd) {
                        Ok(quit) => {
                            if quit {
                                let _ = self.db.close();
                                return ExitCode::SUCCESS;
                            }
                        }
                        Err(e) => eprintln!("{e}"),
                    }
                    continue;
                }
            }
            buffer.push_str(&line);
            if statement_complete(&buffer) {
                let sql = std::mem::take(&mut buffer);
                if let Err(e) = self.execute(&sql) {
                    print_error(&e, &sql);
                }
            }
        }
    }

    fn run_script(&mut self, sql: &str) -> ExitCode {
        let mut buffer = String::new();
        for line in sql.lines() {
            let trimmed = line.trim();
            if buffer.is_empty() && trimmed.starts_with('.') {
                match self.dot_command(trimmed.trim_start_matches('.')) {
                    Ok(quit) => {
                        if quit {
                            return ExitCode::SUCCESS;
                        }
                    }
                    Err(e) => {
                        print_error(&e, trimmed);
                        return ExitCode::from(1);
                    }
                }
                continue;
            }
            buffer.push_str(line);
            buffer.push('\n');
            if statement_complete(&buffer) {
                let statement = std::mem::take(&mut buffer);
                if let Err(e) = self.execute(&statement) {
                    print_error(&e, &statement);
                    return ExitCode::from(1);
                }
            }
        }
        if !buffer.trim().is_empty() {
            if let Err(e) = self.execute(&buffer) {
                print_error(&e, &buffer);
                return ExitCode::from(1);
            }
        }
        ExitCode::SUCCESS
    }

    fn execute(&mut self, sql: &str) -> Result<(), KestrelError> {
        let start = Instant::now();
        let results = self.db.execute(&mut self.session, sql)?;
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        for result in &results {
            self.print_result(result);
        }
        if self.timer {
            println!("Time: {elapsed:.3} ms");
        }
        Ok(())
    }

    fn print_result(&self, result: &QueryResult) {
        if let Some(raw) = &result.raw {
            println!("{raw}");
            return;
        }
        if let Some(message) = &result.message {
            println!("{message}");
            return;
        }
        if !result.has_rows() {
            if result.rows_affected > 0 {
                println!("{} row(s) affected", result.rows_affected);
            } else {
                println!("OK");
            }
            return;
        }
        match self.mode {
            Mode::Table => print_table(&result.columns, &result.rows),
            Mode::Lines => print_lines(&result.columns, &result.rows),
            Mode::Csv => print_csv(&result.columns, &result.rows),
        }
    }

    fn dot_command(&mut self, cmd: &str) -> Result<bool, KestrelError> {
        let (name, rest) = match cmd.split_once(char::is_whitespace) {
            Some((n, r)) => (n, r.trim()),
            None => (cmd, ""),
        };
        match name.to_ascii_lowercase().as_str() {
            "quit" | "exit" => return Ok(true),
            "help" => print_help(),
            "open" => {
                if rest.is_empty() {
                    return Err(usage(".open FILE"));
                }
                let _ = self.db.close();
                let path = PathBuf::from(rest);
                let label = path.display().to_string();
                self.db = Database::open(Some(path.as_path()))?;
                self.path_label = label.clone();
                self.session = Session::new();
                println!("opened {label}");
            }
            "tables" => {
                let mut names: Vec<String> = self
                    .db
                    .catalog()
                    .tables
                    .iter()
                    .map(|t| t.name.clone())
                    .collect();
                names.sort();
                for n in names {
                    println!("{n}");
                }
            }
            "schema" => {
                for table in &self.db.catalog().tables {
                    println!("{}", render_create_table(table));
                }
                for index in &self.db.catalog().indexes {
                    if index.is_pk {
                        continue;
                    }
                    let unique = if index.unique { "UNIQUE " } else { "" };
                    let table = self
                        .db
                        .catalog()
                        .table_by_id(index.table_id)
                        .map(|t| t.name.as_str())
                        .unwrap_or("?");
                    let cols: Vec<String> = index
                        .columns
                        .iter()
                        .filter_map(|c| table_meta_column(self, index.table_id, *c))
                        .collect();
                    println!(
                        "CREATE {unique}INDEX {} ON {table} ({});",
                        index.name,
                        cols.join(", ")
                    );
                }
            }
            "indexes" => {
                for index in &self.db.catalog().indexes {
                    let table = self
                        .db
                        .catalog()
                        .table_by_id(index.table_id)
                        .map(|t| t.name.as_str())
                        .unwrap_or("?");
                    let kind = match (index.is_pk, index.unique) {
                        (true, _) => "primary key",
                        (false, true) => "unique",
                        (false, false) => "secondary",
                    };
                    println!("{:<24} {:<12} {}", index.name, table, kind);
                }
            }
            "mode" => match Mode::parse(rest) {
                Some(m) => {
                    self.mode = m;
                    println!("mode: {}", mode_name(m));
                }
                None => return Err(usage(".mode table|lines|csv")),
            },
            "timer" => match rest.to_ascii_lowercase().as_str() {
                "on" => {
                    self.timer = true;
                    println!("timer: on");
                }
                "off" => {
                    self.timer = false;
                    println!("timer: off");
                }
                _ => return Err(usage(".timer on|off")),
            },
            other => {
                return Err(usage(&format!(
                    "unknown command '{other}'; type .help for the list"
                )));
            }
        }
        Ok(false)
    }
}

fn table_meta_column(repl: &Repl, table_id: u32, column: usize) -> Option<String> {
    repl.db
        .catalog()
        .table_by_id(table_id)
        .and_then(|t| t.columns.get(column))
        .map(|c| c.name.clone())
}

fn mode_name(mode: Mode) -> &'static str {
    match mode {
        Mode::Table => "table",
        Mode::Lines => "lines",
        Mode::Csv => "csv",
    }
}

fn usage(message: &str) -> KestrelError {
    KestrelError::parse(message, kestrel_sql::Span::start())
}

fn render_create_table(table: &kestrel_sql::catalog::TableMeta) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let _ = write!(out, "CREATE TABLE {} (", table.name);
    for (i, c) in table.columns.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "{} {}", c.name, c.data_type.full_name());
        if !c.nullable {
            out.push_str(" NOT NULL");
        }
    }
    if !table.pk_columns.is_empty() {
        let cols: Vec<&str> = table
            .pk_columns
            .iter()
            .filter_map(|i| table.columns.get(*i).map(|c| c.name.as_str()))
            .collect();
        let _ = write!(out, ", PRIMARY KEY ({})", cols.join(", "));
    }
    out.push_str(");");
    out
}

fn print_help() {
    println!(
        ".open FILE           open (or create) a database file
.schema              show CREATE TABLE and CREATE INDEX statements
.tables              list tables
.indexes             list indexes
.mode table|lines|csv
                     select the output format
.timer on|off        print the wall time of each statement
.quit or .exit       leave the shell

SQL statements end with ';'. Multi-line statements continue until one does.
Dot-commands must start a line. EXPLAIN [ANALYZE] SELECT ... shows plans."
    );
}

/// True when `sql` holds a semicolon that terminates a statement: outside
/// string literals and comments.
fn statement_complete(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        if bytes.get(i + 1) == Some(&b'\'') {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < bytes.len() && !(bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/')) {
                    i += 1;
                }
                i += 1;
            }
            b';' => return true,
            _ => {}
        }
        i += 1;
    }
    false
}

fn print_error(e: &KestrelError, sql: &str) {
    match e.span() {
        Some(span) => {
            eprintln!("error: {e}");
            if let Some(line) = sql.lines().nth(span.line as usize - 1) {
                eprintln!("  {line}");
                eprintln!("  {}^", " ".repeat(span.column as usize - 1));
            }
        }
        None => eprintln!("error: {e}"),
    }
}

fn display(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn print_table(columns: &[String], rows: &[Vec<Value>]) {
    const MAX_WIDTH: usize = 60;
    let mut widths: Vec<usize> = columns
        .iter()
        .map(|c| c.chars().count().min(MAX_WIDTH))
        .collect();
    for row in rows {
        for (i, v) in row.iter().enumerate() {
            if let Some(w) = widths.get_mut(i) {
                *w = (*w).max(display(v).chars().count().min(MAX_WIDTH));
            }
        }
    }
    let mut out = String::new();
    for (i, c) in columns.iter().enumerate() {
        if i > 0 {
            out.push_str(" | ");
        }
        out.push_str(&pad(c, widths[i]));
    }
    println!("{out}");
    let sep: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
    println!("{}", sep.join("+"));
    for row in rows {
        let mut line = String::new();
        for (i, v) in row.iter().enumerate() {
            if i > 0 {
                line.push_str(" | ");
            }
            line.push_str(&pad(&display(v), widths[i]));
        }
        println!("{line}");
    }
    if rows.is_empty() {
        println!("(0 rows)");
    } else {
        println!("({} rows)", rows.len());
    }
}

fn pad(s: &str, width: usize) -> String {
    let mut out = String::new();
    for ch in s.chars().take(width) {
        out.push(ch);
    }
    let len = out.chars().count();
    if len < width {
        out.push_str(&" ".repeat(width - len));
    }
    out
}

fn print_lines(columns: &[String], rows: &[Vec<Value>]) {
    for (n, row) in rows.iter().enumerate() {
        if n > 0 {
            println!();
        }
        for (i, v) in row.iter().enumerate() {
            let name = columns.get(i).cloned().unwrap_or_default();
            println!("{name} = {}", display(v));
        }
    }
}

fn print_csv(columns: &[String], rows: &[Vec<Value>]) {
    println!(
        "{}",
        columns
            .iter()
            .map(|c| csv_field(c))
            .collect::<Vec<_>>()
            .join(",")
    );
    for row in rows {
        println!(
            "{}",
            row.iter()
                .map(|v| csv_field(&display(v)))
                .collect::<Vec<_>>()
                .join(",")
        );
    }
}

fn csv_field(s: &str) -> String {
    if s.contains([',', '"', '\n']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}
