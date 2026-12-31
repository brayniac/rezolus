//! What `dashboard::fidelity` costs on a wide metric beside the chart's own
//! query: `cargo test --release -p viewer --test fidelity_cost -- --ignored
//! --nocapture`.

use std::time::Instant;

use metriken_query::QueryOptions;
use rez::fixtures::{ANCHOR, Finish, Source, counter, snap, write_dendro};
use rez::reader::RezReader;

#[test]
#[ignore]
fn a_wide_counter() {
    const SERIES: u64 = 500;
    const ROWS: u64 = 3600;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wide.dendro");
    let rows = (0..ROWS)
        .map(|s| {
            let ts = ANCHOR + s * 1_000_000_000;
            let counters = (0..SERIES)
                .map(|id| {
                    let mut c = counter("wide", "wide", s * (id + 1), None);
                    c.metadata.insert("id".to_string(), id.to_string());
                    c.name = format!("wide/{id}");
                    c
                })
                .collect();
            (snap(ts, counters, vec![]), ts)
        })
        .collect();
    write_dendro(&path, &[Source::rezolus(rows)], None, Finish::Finalized);
    let r = RezReader::open_recordings(&path, metriken_storage::BufferPool::new(256 << 20))
        .unwrap()
        .remove(0)
        .1;
    let t0 = ANCHOR as f64 / 1e9;
    let opts = QueryOptions::default();
    for (label, start, end) in [
        ("whole hour", t0, t0 + (ROWS - 1) as f64),
        ("five minutes", t0 + 1800.0, t0 + 2100.0),
    ] {
        for q in ["sum(irate(wide[5m]))", "sum by (id) (irate(wide[5m]))"] {
            for _ in 0..2 {
                let begin = Instant::now();
                dashboard::display_wire::display_query(
                    &r,
                    q,
                    start,
                    end,
                    1.0,
                    200,
                    [0.25, 0.75],
                    &opts,
                )
                .unwrap();
                let chart = begin.elapsed();
                let begin = Instant::now();
                dashboard::fidelity::fidelity(
                    &r,
                    q,
                    start,
                    end,
                    1.0,
                    dashboard::fidelity::display(Some(200), start, end, None, None),
                    &opts,
                )
                .unwrap();
                let fid = begin.elapsed();
                println!("{label} {q}: chart {chart:.1?}, fidelity {fid:.1?}");
            }
        }
    }
}

/// `fidelity` beside the chart's own query for a counter of 100 series read
/// every 100 ms for an hour, and of 200 series read every second for eight
/// hours.
#[test]
#[ignore]
fn a_fast_or_long_counter() {
    for (period_ms, rows, series) in [(100u64, 36_000u64, 100u64), (1000, 28_800, 200)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("w.dendro");
        let rows_v = (0..rows)
            .map(|s| {
                let ts = ANCHOR + s * period_ms * 1_000_000;
                let counters = (0..series)
                    .map(|id| {
                        let mut c = counter("w", "w", s * (id + 1), None);
                        c.metadata.insert("id".to_string(), id.to_string());
                        c.name = format!("w/{id}");
                        c
                    })
                    .collect();
                (snap(ts, counters, vec![]), ts)
            })
            .collect();
        write_dendro(&path, &[Source::rezolus(rows_v)], None, Finish::Finalized);
        let r = RezReader::open_recordings(&path, metriken_storage::BufferPool::new(256 << 20))
            .unwrap()
            .remove(0)
            .1;
        let t0 = ANCHOR as f64 / 1e9;
        let end = t0 + (rows - 1) as f64 * period_ms as f64 / 1e3;
        let step = (period_ms as f64 / 1e3).min(1.0);
        let opts = QueryOptions::default();
        let q = "sum(irate(w[5m]))";
        for _ in 0..2 {
            let begin = Instant::now();
            dashboard::display_wire::display_query(&r, q, t0, end, step, 200, [0.25, 0.75], &opts)
                .unwrap();
            let chart = begin.elapsed();
            let begin = Instant::now();
            dashboard::fidelity::fidelity(
                &r,
                q,
                t0,
                end,
                step,
                dashboard::fidelity::display(Some(200), t0, end, None, None),
                &opts,
            )
            .unwrap();
            println!(
                "{period_ms} ms x {rows} rows x {series} series: chart {chart:.1?}, fidelity {:.1?}",
                begin.elapsed()
            );
        }
    }
}

/// Every plot's query and scope in a section's JSON.
fn section_plots(v: &serde_json::Value, out: &mut Vec<(String, Option<String>)>) {
    use serde_json::Value;
    match v {
        Value::Object(map) => {
            if let Some(Value::String(q)) = map.get("promql_query") {
                let scope = map.get("scope").and_then(Value::as_array).map(|uuids| {
                    uuids
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(",")
                });
                out.push((q.clone(), scope));
            }
            map.values().for_each(|v| section_plots(v, out));
        }
        Value::Array(items) => items.iter().for_each(|v| section_plots(v, out)),
        _ => {}
    }
}

/// What one dashboard page's charts cost to judge, one `fidelity` per
/// chart and in one `fidelity_batch` (the shortest of three of each,
/// alternated), over the whole recording at its interval with a 200-point budget
/// (what a dashboard draws on opening a section), on the committed
/// recordings: `cargo test --release -p viewer --test fidelity_cost
/// a_dashboard_page -- --ignored --nocapture`.
#[test]
#[ignore]
fn a_dashboard_page() {
    for path in [
        "tests/fixtures/released/v5.33.2-linux.dendro",
        "site/viewer/data/demo.dendro",
        "site/viewer/data/cachecannon.dendro",
        "site/viewer/data/c24.dendro",
        "site/viewer/data/disagg/sglang-nixl-16c.dendro",
    ] {
        let file = format!("{}/../../{path}", env!("CARGO_MANIFEST_DIR"));
        let viewer = viewer::Viewer::new(std::fs::read(&file).unwrap(), path).unwrap();
        let info: serde_json::Value = serde_json::from_str(&viewer.info()).unwrap();
        let (start, end) = (
            info["minTime"].as_f64().unwrap(),
            info["maxTime"].as_f64().unwrap(),
        );
        let step = info["interval"].as_f64().unwrap();
        let sections: serde_json::Value = serde_json::from_str(&viewer.get_sections()).unwrap();
        println!("{path}: {:.0}s at {step}s", end - start);
        for s in sections.as_array().unwrap() {
            let route = s["route"].as_str().unwrap().trim_start_matches('/');
            let Some(body) = viewer.get_section(route) else {
                continue;
            };
            let mut plots = Vec::new();
            section_plots(&serde_json::from_str(&body).unwrap(), &mut plots);
            if plots.is_empty() {
                continue;
            }
            let mut selectors = std::collections::HashSet::new();
            let mut total = 0usize;
            for (q, _) in &plots {
                for span in dashboard::combined::selector_spans(q) {
                    let sel = q[span.range()].to_string();
                    selectors.insert(sel);
                    total += 1;
                }
            }
            let charts: Vec<serde_json::Value> = plots
                .iter()
                .enumerate()
                .map(|(i, (q, scope))| {
                    serde_json::json!({"id": i.to_string(), "query": q, "scope": scope, "points": 200})
                })
                .collect();
            let body =
                serde_json::json!({"start": start, "end": end, "step": step, "charts": charts})
                    .to_string();
            // Three of each, alternated; the shortest of each is printed.
            let mut one_by_one = std::time::Duration::MAX;
            let mut batch = std::time::Duration::MAX;
            for _ in 0..3 {
                let begin = Instant::now();
                for (q, scope) in &plots {
                    viewer.fidelity(q, start, end, step, 200, "grid", scope.clone(), None, None);
                }
                one_by_one = one_by_one.min(begin.elapsed());
                let begin = Instant::now();
                viewer.fidelity_batch(&body);
                batch = batch.min(begin.elapsed());
            }
            println!(
                "  {route}: {} charts, {total} selectors ({} distinct): \
                 one by one {one_by_one:.1?}, batch {batch:.1?}",
                plots.len(),
                selectors.len(),
            );
        }
    }
}
