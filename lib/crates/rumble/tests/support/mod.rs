//! A database per test, one call to run a document, and seeded random values.

// every test file uses a part of it
#![allow(dead_code)]

use std::io::Write;
use std::process::{Command, Stdio};

use rumble::{Ctx, Rumble};
use serde_json::Value as Json;

/// Runs SQL and returns what it prints: a line per row, `|` between columns.
pub fn psql(url: &str, sql: &str) -> String {
    let mut psql = Command::new("psql")
        .args([url, "-v", "ON_ERROR_STOP=1", "-qAt", "-f", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = psql.stdin.take().unwrap();
    let sql = sql.to_owned();
    let writer = std::thread::spawn(move || stdin.write_all(sql.as_bytes()));
    let out = psql.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().trim_end().to_string()
}

/// The JSON a statement returns, one value per line of its output.
pub fn json_lines(url: &str, sql: &str) -> Vec<Json> {
    psql(url, sql).lines().map(|line| serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"))).collect()
}

/// The test server: DATABASE_URL, or the local one from dev.docker-compose.yml.
fn server() -> String {
    std::env::var("DATABASE_URL").unwrap_or_else(|_| "postgresql://postgres:postgres@localhost:5432/postgres".into())
}

/// A database of its own for one test, removed again when the test ends.
pub struct Database {
    pub url: String,
    name: String,
}

impl Database {
    /// Creates it and runs `sql` in it.
    pub fn new(name: &str, sql: &str) -> Self {
        let server = server();
        let name = format!("rumble_rs_test_{name}");
        psql(&server, &format!("drop database if exists {name} with (force);\ncreate database {name};"));

        let url = format!("{}/{name}", &server[..server.rfind('/').unwrap()]);
        let database = Self { url, name };
        psql(&database.url, sql);
        database
    }

    /// One that stays for the next run, set up with `sql` the first time.
    pub fn kept(name: &str, sql: &str) -> Self {
        let server = server();
        let url = format!("{}/rumble_rs_{name}", &server[..server.rfind('/').unwrap()]);
        let exists = psql(&server, &format!("select count(*) from pg_database where datname = 'rumble_rs_{name}'"));
        if exists == "0" {
            psql(&server, &format!("create database rumble_rs_{name}"));
            psql(&url, sql);
        }

        Self { url, name: String::new() }
    }

    pub fn sql(&self, sql: &str) -> String {
        psql(&self.url, sql)
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        if self.name.is_empty() {
            return;
        }

        let sql = format!("drop database if exists {} with (force)", self.name);
        let _ = Command::new("psql").args([&server(), "-qc", &sql]).output();
    }
}

/// Runs a document that must not fail; its data.
pub async fn data(r: &Rumble, context: Ctx, document: &str) -> Json {
    let res = r.execute(r.session(context), document).await;
    assert!(res.errors.is_empty(), "{document}: {:?}", res.errors);
    res.data.into_json().unwrap()
}

/// Random values that repeat for the same seed.
pub struct Random {
    /// `RUMBLE_TEST_SEED`, or 1. Belongs into the message of a failed test.
    pub seed: u64,
    state: u64,
}

impl Random {
    pub fn seeded() -> Self {
        let seed = std::env::var("RUMBLE_TEST_SEED").map_or(1, |seed| seed.parse().unwrap());
        Self { seed, state: seed }
    }

    /// The next number (SplitMix64).
    fn next(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let z = (self.state ^ (self.state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A number from 0 up to, but without, `n`.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// `true` in this many of 100 cases.
    pub fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }

    pub fn pick<T: Clone>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())].clone()
    }
}
