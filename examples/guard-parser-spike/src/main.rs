//! Parser spike for 2AMLogic/loom#17177: run each candidate over the corpus
//! and print what the ADR's table needs.
//!
//!   guard-parser-spike corpus corpus/corpus.json [ITERS] [DETAIL.json]
//!   guard-parser-spike cold   corpus/corpus.json [SPAWNS]
//!   guard-parser-spike once   <backend> <base64-command>
//!
//! Build with `--features brush,ts,conch` for every backend; `lex` (the
//! existing loom-daemon lexer) is always present.

mod extract;
mod lex_seed;
#[cfg(feature = "brush")]
mod p_brush;
#[cfg(feature = "conch")]
mod p_conch;
mod p_lex;
#[cfg(feature = "ts")]
mod p_ts;

use base64::Engine;
use extract::Extract;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

type Res = Result<(Option<Extract>, usize), String>;

fn backends() -> Vec<(&'static str, fn(&str) -> Res)> {
    let mut v: Vec<(&'static str, fn(&str) -> Res)> = Vec::new();
    #[cfg(feature = "brush")]
    v.push(("brush-parser", |s| p_brush::extract(s).map(|(e, n)| (Some(e), n))));
    #[cfg(feature = "ts")]
    v.push(("tree-sitter-bash", |s| p_ts::extract(s).map(|(e, n)| (Some(e), n))));
    #[cfg(feature = "conch")]
    v.push(("conch-parser", |s| p_conch::parse(s).map(|_| (None, 0))));
    v.push(("lex.rs (seed)", |s| p_lex::extract(s).map(|(e, n)| (Some(e), n))));
    v
}

struct Row {
    id: String,
    construct: String,
    cmd: String,
    bash_ok: bool,
    expect: Value,
}

fn load(path: &str) -> Vec<Row> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .map(|r| Row {
            id: r["id"].as_str().unwrap().into(),
            construct: r["construct"].as_str().unwrap().into(),
            cmd: String::from_utf8(
                base64::engine::general_purpose::STANDARD
                    .decode(r["b64"].as_str().unwrap())
                    .unwrap(),
            )
            .unwrap(),
            bash_ok: r["bash_ok"].as_bool().unwrap(),
            expect: r["expect"].clone(),
        })
        .collect()
}

fn sorted(v: &[String]) -> Vec<String> {
    let mut v = v.to_vec();
    v.sort();
    v
}

fn strs(v: &Value) -> Option<Vec<String>> {
    v.as_array()
        .map(|a| a.iter().map(|x| x.as_str().unwrap().to_string()).collect())
}

/// Score one probe column: Some(true/false) when scored, None when not.
fn score(expect: &Value, ex: &Option<Extract>) -> Vec<(&'static str, Option<bool>, String)> {
    let mut out = Vec::new();
    let Some(ex) = ex else {
        return ["names", "writes", "heredocs", "cds"]
            .iter()
            .map(|c| (*c, None, "no extractor".to_string()))
            .collect();
    };
    if let Some(n) = strs(&expect["names"]) {
        let got = sorted(&ex.names);
        out.push(("names", Some(got == sorted(&n)), format!("{got:?}")));
    }
    if let Some(w) = strs(&expect["writes"]) {
        match &ex.writes {
            Some(g) => {
                let got = sorted(g);
                out.push(("writes", Some(got == sorted(&w)), format!("{got:?}")));
            }
            None => out.push(("writes", Some(false), "not exposed".into())),
        }
    }
    if let Some(h) = expect["heredocs"].as_array() {
        let want: Vec<(String, bool)> = h
            .iter()
            .map(|p| (p[0].as_str().unwrap().into(), p[1].as_bool().unwrap()))
            .collect();
        match &ex.heredocs {
            Some(g) => out.push(("heredocs", Some(*g == want), format!("{g:?}"))),
            None => out.push(("heredocs", Some(false), "not exposed".into())),
        }
    }
    if let Some(c) = strs(&expect["cds"]) {
        out.push(("cds", Some(ex.cds == c), format!("{:?}", ex.cds)));
    }
    out
}

fn pct(sorted_ns: &[u128], p: f64) -> u128 {
    if sorted_ns.is_empty() {
        return 0;
    }
    let i = ((sorted_ns.len() as f64 - 1.0) * p).round() as usize;
    sorted_ns[i]
}

fn us(ns: u128) -> String {
    format!("{:.1}", ns as f64 / 1000.0)
}

fn corpus(path: &str, iters: usize, detail_out: Option<&str>) {
    let rows = load(path);
    let n_bash_ok = rows.iter().filter(|r| r.bash_ok).count();
    println!(
        "corpus: {} commands ({} probes); bash -n accepts {}",
        rows.len(),
        rows.iter().filter(|r| r.id.starts_with('p')).count(),
        n_bash_ok
    );
    println!();
    println!("| backend | accepts | agrees with bash -n | false reject | false accept | probe cols ok | nested errs | p50 µs | p99 µs | max µs |");
    println!("|---|---|---|---|---|---|---|---|---|---|");
    let mut detail = serde_json::Map::new();
    for (name, f) in backends() {
        let mut accepts = 0;
        let mut false_reject = Vec::new();
        let mut false_accept = Vec::new();
        let mut cols_ok = 0;
        let mut cols = 0;
        let mut col_fail = Vec::new();
        let mut nested = 0;
        let mut times: Vec<u128> = Vec::with_capacity(rows.len() * iters);
        // Time whole passes over the corpus rather than one command N times in
        // a row: brush-parser memoises tokenizing and word parsing in 64-entry
        // caches, which a repeat of the same string would hit. Cycling 3k
        // distinct commands evicts every entry, as one hook process (a cold
        // cache) would see.
        for _ in 0..iters {
            for r in &rows {
                let t = Instant::now();
                let x = f(std::hint::black_box(&r.cmd));
                times.push(t.elapsed().as_nanos());
                std::hint::black_box(x).ok();
            }
        }
        for r in &rows {
            let res = f(&r.cmd);
            let ok = res.is_ok();
            if ok {
                accepts += 1;
            }
            if r.bash_ok && !ok {
                false_reject.push(json!({"id": r.id, "construct": r.construct,
                    "err": res.as_ref().err(), "cmd": r.cmd.chars().take(160).collect::<String>()}));
            }
            if !r.bash_ok && ok {
                false_accept
                    .push(json!({"id": r.id, "cmd": r.cmd.chars().take(160).collect::<String>()}));
            }
            if let Ok((_, ne)) = &res {
                nested += ne;
            }
            if !r.expect.is_null() {
                let ex = match &res {
                    Ok((e, _)) => e.clone(),
                    Err(_) => Some(Extract::default()),
                };
                for (col, okc, got) in score(&r.expect, &ex) {
                    if let Some(okc) = okc {
                        cols += 1;
                        if okc && res.is_ok() {
                            cols_ok += 1;
                        } else {
                            col_fail.push(json!({"id": r.id, "construct": r.construct, "col": col,
                                "got": got, "parsed": res.is_ok()}));
                        }
                    }
                }
            }
        }
        times.sort_unstable();
        let agree = rows.len() - false_reject.len() - false_accept.len();
        println!(
            "| {name} | {accepts}/{} | {agree}/{} | {} | {} | {}/{} | {} | {} | {} | {} |",
            rows.len(),
            rows.len(),
            false_reject.len(),
            false_accept.len(),
            if cols == 0 {
                "n/a".to_string()
            } else {
                cols_ok.to_string()
            },
            cols,
            nested,
            us(pct(&times, 0.50)),
            us(pct(&times, 0.99)),
            us(*times.last().unwrap_or(&0)),
        );
        detail.insert(
            name.into(),
            json!({"false_reject": false_reject, "false_accept": false_accept, "probe_failures": col_fail}),
        );
    }
    if let Some(p) = detail_out {
        std::fs::write(p, serde_json::to_string_pretty(&Value::Object(detail)).unwrap()).unwrap();
    }
}

/// Cold start: spawn this binary once per command, as the hook would.
fn cold(path: &str, spawns: usize) {
    let rows = load(path);
    let exe = std::env::current_exe().unwrap();
    let step = (rows.len() / spawns).max(1);
    let mut names: Vec<&str> = vec!["none"];
    names.extend(backends().iter().map(|(n, _)| *n));
    println!("| backend | spawns | p50 ms | p99 ms | max ms |");
    println!("|---|---|---|---|---|");
    for name in names {
        let mut t: Vec<Duration> = Vec::new();
        for r in rows.iter().step_by(step).take(spawns) {
            let b64 = base64::engine::general_purpose::STANDARD.encode(&r.cmd);
            let s = Instant::now();
            let st = std::process::Command::new(&exe)
                .args(["once", name, &b64])
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            t.push(s.elapsed());
            assert!(st.success());
        }
        t.sort();
        let ms = |d: Duration| format!("{:.2}", d.as_secs_f64() * 1000.0);
        let p = |q: f64| t[((t.len() as f64 - 1.0) * q).round() as usize];
        println!(
            "| {name} | {} | {} | {} | {} |",
            t.len(),
            ms(p(0.5)),
            ms(p(0.99)),
            ms(*t.last().unwrap())
        );
    }
}

fn once(name: &str, b64: &str) {
    let cmd = String::from_utf8(
        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap(),
    )
    .unwrap();
    if name == "none" {
        println!("{}", cmd.len());
        return;
    }
    let (_, f) = backends()
        .into_iter()
        .find(|(n, _)| *n == name)
        .expect("backend");
    match f(&cmd) {
        Ok((Some(e), n)) => println!("ok nested_errors={n} {e:?}"),
        Ok((None, _)) => println!("ok"),
        Err(e) => println!("err {e}"),
    }
}

fn main() {
    let a: Vec<String> = std::env::args().collect();
    match a.get(1).map(String::as_str) {
        Some("corpus") => corpus(
            &a[2],
            a.get(3).map(|s| s.parse().unwrap()).unwrap_or(20),
            a.get(4).map(String::as_str),
        ),
        Some("cold") => cold(&a[2], a.get(3).map(|s| s.parse().unwrap()).unwrap_or(200)),
        Some("once") => once(&a[2], &a[3]),
        _ => eprintln!("usage: see the module doc"),
    }
}
