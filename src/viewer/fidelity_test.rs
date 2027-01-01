//! The server's `/api/v1/fidelity` and the WASM viewer's `fidelity` give
//! the same figures for the same archive and query.

use std::path::Path;

use rez::fixtures::{
    counter, gauge, one_run_at, snap, with_histogram, write_dendro, Finish, Recording, Source,
    ANCHOR,
};

use super::combined_test::{uuids_of, view};
use super::routes::{
    fidelity_batch_response, fidelity_batch_until, fidelity_response, FidelityParams,
};

const SEC: u64 = 1_000_000_000;

/// A 1 s gauge with a hole, a 60 s gauge and a 60 s histogram beside it,
/// and a 1 s counter from 300 s on.
fn cadences(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("cadences.dendro");
    let rows = (0..=600u64)
        .filter(|s| !(200..=204).contains(s))
        .map(|s| {
            let ts = ANCHOR + s * SEC;
            let mut g = vec![gauge("fast_g", "fast", s as i64, None)];
            if s % 60 == 0 {
                g.push(gauge("slow_g", "slow", 1, None));
            }
            let c = if s >= 300 {
                vec![counter("late_c", "late", s * 10, None)]
            } else {
                vec![]
            };
            let mut row = snap(ts, c, g);
            if s % 60 == 0 {
                row = with_histogram(row, "lat", "lat", 1000, s + 1);
            }
            (row, ts)
        })
        .collect();
    write_dendro(&path, &[Source::rezolus(rows)], None, Finish::Finalized);
    path
}

/// The server's answer and the WASM viewer's for one request, as JSON.
fn both(path: &Path, params: FidelityParams) -> (serde_json::Value, serde_json::Value) {
    let state = view(path, &[]);
    let server = serde_json::to_value(&fidelity_response(&state, &params).0).unwrap();
    let mut reg = viewer::WasmCaptureRegistry::new();
    reg.attach("baseline", std::fs::read(path).unwrap(), "run.dendro")
        .unwrap();
    let wasm = reg
        .fidelity(
            "baseline",
            &params.query,
            params.start,
            params.end,
            params.step,
            params.points.unwrap_or(0),
            params.rate_mode.as_deref().unwrap_or("grid"),
            params.scope.clone(),
            params.drawn_start,
            params.drawn_end,
        )
        .unwrap();
    (server, serde_json::from_str(&wasm).unwrap())
}

fn params(query: &str, end_s: u64, points: Option<usize>, scope: Option<String>) -> FidelityParams {
    let t0 = ANCHOR as f64 / 1e9;
    FidelityParams {
        query: query.to_string(),
        start: t0,
        end: t0 + end_s as f64,
        step: 1.0,
        points,
        scope,
        ..FidelityParams::default()
    }
}

#[test]
fn both_viewers_give_the_same_fidelity() {
    let dir = tempfile::tempdir().unwrap();
    let path = cadences(dir.path());
    for (query, points) in [
        ("fast_g", None),
        ("fast_g", Some(75)),
        ("slow_g", None),
        ("fast_g / slow_g", Some(300)),
        ("histogram_quantile(0.5, lat)", None),
        ("histogram_heatmap(lat, 4)", None),
        ("irate(late_c[1m])", None),
    ] {
        let (server, wasm) = both(&path, params(query, 600, points, None));
        assert_eq!(server["status"], "success", "{query}: {server}");
        assert_eq!(wasm, server, "{query} {points:?}");
    }
    // The figures themselves, so equal answers are not equally empty.
    let reasons = |v: &serde_json::Value| -> Vec<String> {
        v["data"]["degraded"]
            .as_array()
            .unwrap()
            .iter()
            .map(|d| d["reason"].as_str().unwrap().to_string())
            .collect()
    };
    let (server, _) = both(&path, params("fast_g", 600, None, None));
    assert_eq!(reasons(&server), ["gaps"]);
    assert_eq!(server["data"]["verdict"], "degraded");
    // The engine evaluates the ratio at the slow gauge's rows, a minute
    // apart, so it is not coarse, and the fast one's 6 s hole is listed but
    // does not show.
    let (server, _) = both(&path, params("fast_g / slow_g", 600, None, None));
    assert_eq!(reasons(&server), Vec::<String>::new());
    assert_eq!(server["data"]["verdict"], "faithful");
    assert_eq!(server["data"]["evaluated_at"], "slow_g");
    assert_eq!(server["data"]["plotted_step"], 60.0);
    assert_eq!(server["data"]["metrics"][1]["gaps"][0]["interval"], 6.0);
    // A histogram's quantile is drawn once per row.
    let (server, _) = both(
        &path,
        params("histogram_quantile(0.5, lat)", 600, None, None),
    );
    assert_eq!(server["data"]["per_row"], "lat");
    assert_eq!(server["data"]["plotted_step"], 60.0);
    assert_eq!(server["data"]["verdict"], "faithful");
    let (server, _) = both(&path, params("histogram_heatmap(lat, 4)", 600, None, None));
    assert_eq!(server["data"]["stride"], 4.0);
    assert_eq!(reasons(&server), ["coarse"]);
    // A counter's late start names its first sample, with its kind.
    let (server, _) = both(&path, params("irate(late_c[1m])", 600, None, None));
    let d = &server["data"]["degraded"][0];
    assert_eq!(d["reason"], "missing_before");
    assert_eq!(d["kind"], "counter");
    assert_eq!(d["first"], ANCHOR as f64 / 1e9 + 300.0);
}

#[test]
fn both_viewers_read_a_zoom_raw_mode_and_absent_names_alike() {
    let dir = tempfile::tempdir().unwrap();
    let path = cadences(dir.path());
    let t0 = ANCHOR as f64 / 1e9;
    // A zoomed display chart: 120 s of a chart drawn over 600 s in 60
    // buckets, so a point is still 10 s.
    let zoomed = FidelityParams {
        start: t0 + 100.0,
        end: t0 + 220.0,
        drawn_start: Some(t0),
        drawn_end: Some(t0 + 600.0),
        ..params("fast_g", 600, Some(60), None)
    };
    // Raw mode, and an absent name beside a measured one.
    let raw = FidelityParams {
        rate_mode: Some("raw".into()),
        ..params("slow_g", 600, None, None)
    };
    let absent = params("fast_g or gone", 600, None, None);
    for p in [zoomed, raw, absent] {
        let what = format!("{} {:?} {:?}", p.query, p.rate_mode, p.drawn_start);
        let (server, wasm) = both(&path, p);
        assert_eq!(server["status"], "success", "{what}: {server}");
        assert_eq!(wasm, server, "{what}");
        match server["data"]["metrics"][0]["metric"].as_str().unwrap() {
            "fast_g" if what.contains("Some(") => {
                assert_eq!(server["data"]["plotted_step"], 10.0, "{server}");
                assert_eq!(server["data"]["statistic"], "median");
            }
            "slow_g" => {
                assert_eq!(server["data"]["plotted_step"], 60.0, "{server}");
                assert_eq!(server["data"]["verdict"], "faithful");
            }
            _ => assert_eq!(server["data"]["absent"][0], "gone", "{server}"),
        }
    }
}

/// Two hosts of one run over ten minutes, `h1` read every second and `h2`
/// every 5 s.
fn two_cadences(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("run.dendro");
    let recording = |host| Recording {
        labels: if host == "h1" {
            &[("source", "rezolus"), ("host", "h1")]
        } else {
            &[("source", "rezolus"), ("host", "h2")]
        },
        metadata: &[("source", "rezolus")],
        cpus: 1,
        busy_ns: 250_000_000,
        counter: None,
    };
    let every_second: Vec<u64> = (0..=600).collect();
    let every_five: Vec<u64> = (0..=600).step_by(5).collect();
    one_run_at(
        &path,
        &[
            (recording("h1"), &every_second),
            (recording("h2"), &every_five),
        ],
    );
    path
}

#[test]
fn both_viewers_give_the_same_fidelity_for_a_combined_archive() {
    let dir = tempfile::tempdir().unwrap();
    let path = two_cadences(dir.path());
    let median = |v: &serde_json::Value| v["data"]["metrics"][0]["median_interval"].as_f64();
    let mut medians = Vec::new();
    for host in ["h1", "h2"] {
        let scope = Some(uuids_of(&path, "host", host).join(","));
        let (server, wasm) = both(
            &path,
            params("sum(irate(cpu_usage[5m]))", 600, None, scope.clone()),
        );
        assert_eq!(server["status"], "success", "{host}: {server}");
        assert_eq!(server["data"]["metrics"][0]["metric"], "cpu_usage");
        assert_eq!(wasm, server, "{host}");
        medians.push(median(&server));
    }
    // Each scope reads its own host's cadence: a lost scope reads both.
    assert_eq!(medians, [Some(1.0), Some(5.0)]);
    // Without a scope the instants of both hosts are joined.
    let (server, wasm) = both(&path, params("sum(irate(cpu_usage[5m]))", 600, None, None));
    assert_eq!(wasm, server);
    assert_eq!(median(&server), Some(1.0));
}

#[test]
fn both_viewers_report_a_query_error_alike() {
    let dir = tempfile::tempdir().unwrap();
    let path = cadences(dir.path());
    let (server, wasm) = both(&path, params("sum(", 600, None, None));
    assert_eq!(server["status"], "error");
    assert_eq!(server["errorType"], "bad_data");
    assert_eq!(wasm, server);
}

#[test]
fn both_viewers_refuse_a_step_that_is_not_a_positive_number() {
    let dir = tempfile::tempdir().unwrap();
    let path = cadences(dir.path());
    for step in [0.0, f64::NAN, -1.0] {
        let mut p = params("fast_g", 600, Some(75), None);
        p.step = step;
        let (server, wasm) = both(&path, p);
        assert_eq!(server["status"], "error", "{step}: {server}");
        assert_eq!(server["errorType"], "bad_data", "{step}");
        assert_eq!(wasm, server, "{step}");
    }
}

/// The server's answer and the WASM viewer's to one page's batch, as JSON.
fn both_batch(path: &Path, body: &serde_json::Value) -> (serde_json::Value, serde_json::Value) {
    let state = view(path, &[]);
    let body = body.to_string();
    let server = serde_json::to_value(&fidelity_batch_response(&state, None, &body).0).unwrap();
    let mut reg = viewer::WasmCaptureRegistry::new();
    reg.attach("baseline", std::fs::read(path).unwrap(), "run.dendro")
        .unwrap();
    let wasm = reg.fidelity_batch("baseline", &body).unwrap();
    let wasm: serde_json::Value = serde_json::from_str(&wasm).unwrap();
    // The same batch judged two charts at a time, as the static site runs
    // it to keep the page responsive, gives the same answer.
    let started: serde_json::Value =
        serde_json::from_str(&reg.fidelity_batch_start("baseline", &body).unwrap()).unwrap();
    let stepped = if started["status"] == "started" {
        let run = started["run"].as_u64().unwrap() as u32;
        let mut steps = 1;
        while !reg.fidelity_batch_step(run, 2).unwrap() {
            steps += 1;
        }
        let charts = wasm["data"].as_array().map_or(0, Vec::len);
        assert_eq!(steps, charts.div_ceil(2).max(1));
        serde_json::from_str(&reg.fidelity_batch_finish(run).unwrap()).unwrap()
    } else {
        started
    };
    assert_eq!(stepped, wasm, "stepped");
    (server, wasm)
}

/// A page of charts in one batch: both viewers give the same answers, and
/// each chart's answer is what `/api/v1/fidelity` gives for it alone, with
/// the page's range and step unless the chart names its own. Charts that
/// read one selector share its read; the answers do not change for it.
#[test]
fn both_viewers_give_the_same_batch_and_it_matches_each_chart() {
    let dir = tempfile::tempdir().unwrap();
    let path = cadences(dir.path());
    let t0 = ANCHOR as f64 / 1e9;
    let body = serde_json::json!({
        "start": t0,
        "end": t0 + 600.0,
        "step": 1.0,
        "charts": [
            {"id": "a", "query": "fast_g"},
            {"id": "b", "query": "fast_g", "points": 75},
            {"id": "c", "query": "slow_g"},
            {"id": "d", "query": "fast_g / slow_g", "points": 300},
            {"id": "e", "query": "histogram_quantile(0.5, lat)"},
            {"id": "f", "query": "irate(late_c[1m])", "step": 15.0},
            {"id": "g", "query": "fast_g", "start": t0 + 100.0, "end": t0 + 220.0,
             "points": 60, "drawn_start": t0, "drawn_end": t0 + 600.0},
            {"id": "h", "query": "slow_g", "rate_mode": "raw"},
            {"id": "i", "query": "sum("},
            {"id": "j", "query": "fast_g", "scope": " , "},
        ],
    });
    let (server, wasm) = both_batch(&path, &body);
    assert_eq!(server["status"], "success", "{server}");
    assert_eq!(wasm, server);
    let answers = server["data"].as_array().unwrap();
    let ids: Vec<&str> = answers.iter().map(|a| a["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]);
    for (chart, answer) in body["charts"].as_array().unwrap().iter().zip(answers) {
        let id = chart["id"].as_str().unwrap();
        let alone = FidelityParams {
            query: chart["query"].as_str().unwrap().to_string(),
            start: chart["start"].as_f64().unwrap_or(t0),
            end: chart["end"].as_f64().unwrap_or(t0 + 600.0),
            step: chart["step"].as_f64().unwrap_or(1.0),
            points: chart["points"].as_u64().map(|p| p as usize),
            rate_mode: chart["rate_mode"].as_str().map(str::to_string),
            scope: chart["scope"].as_str().map(str::to_string),
            drawn_start: chart["drawn_start"].as_f64(),
            drawn_end: chart["drawn_end"].as_f64(),
            ..FidelityParams::default()
        };
        let (single, _) = both(&path, alone);
        let mut expected = single.clone();
        expected
            .as_object_mut()
            .unwrap()
            .insert("id".to_string(), id.into());
        assert_eq!(answer, &expected, "{id}");
    }
    // The verdicts themselves, so equal answers are not equally empty.
    let verdict = |i: usize| answers[i]["data"]["verdict"].as_str();
    assert_eq!(verdict(0), Some("degraded"));
    assert_eq!(answers[2]["data"]["degraded"][0]["reason"], "coarse");
    assert_eq!(verdict(7), Some("faithful"));
    assert_eq!(
        answers[5]["data"]["degraded"][0]["reason"],
        "missing_before"
    );
    assert_eq!(answers[8]["errorType"], "bad_data");
    assert_eq!(answers[9]["errorType"], "bad_data");
}

#[test]
fn both_viewers_refuse_a_batch_alike() {
    let dir = tempfile::tempdir().unwrap();
    let path = cadences(dir.path());
    let too_many: Vec<serde_json::Value> = (0..=dashboard::fidelity::MAX_BATCH)
        .map(|i| serde_json::json!({"id": i.to_string(), "query": "fast_g"}))
        .collect();
    for body in [
        serde_json::json!({"start": 0.0}),
        serde_json::json!({"start": 0.0, "end": 1.0, "step": 1.0, "charts": too_many}),
    ] {
        let (server, wasm) = both_batch(&path, &body);
        assert_eq!(server["status"], "error", "{server}");
        assert_eq!(server["errorType"], "bad_data");
        assert_eq!(wasm, server);
    }
}

/// Charts with one query and different scopes, in one batch, each get
/// their own recording's answer: a read is shared only within a scope.
#[test]
fn a_batch_reads_each_scope_apart() {
    let dir = tempfile::tempdir().unwrap();
    let path = two_cadences(dir.path());
    let t0 = ANCHOR as f64 / 1e9;
    let charts: Vec<serde_json::Value> = ["h1", "h2"]
        .iter()
        .map(|host| {
            serde_json::json!({
                "id": host,
                "query": "sum(irate(cpu_usage[5m]))",
                "scope": uuids_of(&path, "host", host).join(","),
            })
        })
        .collect();
    let body = serde_json::json!({"start": t0, "end": t0 + 600.0, "step": 1.0, "charts": charts});
    let (server, wasm) = both_batch(&path, &body);
    assert_eq!(wasm, server);
    let median = |i: usize| server["data"][i]["data"]["metrics"][0]["median_interval"].as_f64();
    assert_eq!([median(0), median(1)], [Some(1.0), Some(5.0)]);
}

#[test]
fn a_batch_reads_each_range_apart() {
    let dir = tempfile::tempdir().unwrap();
    let path = cadences(dir.path());
    let t0 = ANCHOR as f64 / 1e9;
    let body = serde_json::json!({"start": t0, "end": t0 + 600.0, "step": 1.0, "charts": [
        {"id": "zoomed", "query": "fast_g", "start": t0 + 100.0, "end": t0 + 120.0},
        {"id": "whole", "query": "fast_g"},
    ]});
    let (server, wasm) = both_batch(&path, &body);
    assert_eq!(wasm, server);
    let (alone, _) = both(&path, params("fast_g", 600, None, None));
    assert_eq!(server["data"][1]["data"], alone["data"]);
}

/// A batch whose client has gone stops between charts rather than judging
/// the page to the end: the server's handler sets the flag when axum drops
/// its future.
#[test]
fn a_batch_stops_once_the_client_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let path = cadences(dir.path());
    let state = view(&path, &[]);
    let t0 = ANCHOR as f64 / 1e9;
    let body = serde_json::json!({"start": t0, "end": t0 + 600.0, "step": 1.0, "charts": [
        {"id": "a", "query": "fast_g"},
        {"id": "b", "query": "slow_g"},
        {"id": "c", "query": "fast_g", "step": 5.0},
    ]})
    .to_string();
    let asked = std::cell::Cell::new(0);
    let gone = || {
        asked.set(asked.get() + 1);
        true
    };
    let answer = serde_json::to_value(&fidelity_batch_until(&state, None, &body, &gone).0).unwrap();
    assert_eq!(answer["status"], "error");
    assert_eq!(answer["errorType"], "canceled");
    assert_eq!(asked.get(), 1, "it stops after the first chart");
    // Not gone: every chart is judged, as fidelity_batch_response does.
    let whole =
        serde_json::to_value(&fidelity_batch_until(&state, None, &body, &|| false).0).unwrap();
    let plain = serde_json::to_value(&fidelity_batch_response(&state, None, &body).0).unwrap();
    assert_eq!(whole, plain);
    assert_eq!(whole["data"].as_array().unwrap().len(), 3);
}
