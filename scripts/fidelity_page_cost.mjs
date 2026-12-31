// What one dashboard page's fidelity request costs in the WASM viewer: for
// each built-in section of each recording given, one `fidelity_batch` over
// every plot of the section, the whole recording at its interval with a
// 200-point budget (what a dashboard draws on opening a section). The same
// inputs as crates/viewer/tests/fidelity_cost.rs `a_dashboard_page`, run
// through the built bundle in node:
//
//   ./crates/viewer/build.sh
//   node scripts/fidelity_page_cost.mjs site/viewer/data/demo.dendro ...
//
// Prints each section's chart count, and for each of three runs the time of
// one `fidelity_batch` call, the time of the same batch stepped one chart at
// a time as the static site runs it, and that run's longest step (how long
// the page's thread is held at most). Node
// runs the same wasm32 code as a browser tab; a tab's engine may differ.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const pkgJs = path.join(repoRoot, 'site/viewer/pkg/wasm_viewer.js');
const pkgWasm = path.join(repoRoot, 'site/viewer/pkg/wasm_viewer_bg.wasm');
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'rezolus-fidelity-cost-'));
const copy = path.join(tmp, 'wasm_viewer.mjs');
fs.copyFileSync(pkgJs, copy);
const { initSync, WasmCaptureRegistry } = await import(pathToFileURL(copy).href);
initSync({ module: fs.readFileSync(pkgWasm) });

// Every plot's query and scope in a section's JSON.
const plots = (v, out = []) => {
    if (Array.isArray(v)) { v.forEach((x) => plots(x, out)); return out; }
    if (v && typeof v === 'object') {
        if (typeof v.promql_query === 'string') {
            out.push({ query: v.promql_query, scope: Array.isArray(v.scope) ? v.scope.join(',') : null });
        }
        Object.values(v).forEach((x) => plots(x, out));
    }
    return out;
};

for (const file of process.argv.slice(2)) {
    const reg = new WasmCaptureRegistry();
    reg.attach('baseline', new Uint8Array(fs.readFileSync(file)), path.basename(file));
    const info = JSON.parse(reg.info('baseline'));
    const { minTime: start, maxTime: end, interval: step } = info;
    console.log(`${file}: ${Math.round(end - start)}s at ${step}s`);
    for (const s of JSON.parse(reg.get_sections('baseline'))) {
        const route = s.route.replace(/^\//, '');
        const body = reg.get_section('baseline', route);
        if (!body) continue;
        const charts = plots(JSON.parse(body)).map((p, i) => ({
            id: String(i), query: p.query, scope: p.scope, points: 200,
        }));
        if (charts.length === 0) continue;
        const request = JSON.stringify({ start, end, step, charts });
        // One call (fidelity_batch), then the run the site adapter makes
        // (fidelity_batch_step one chart at a time), alternated three times.
        const whole = [];
        const stepped = [];
        const longest = [];
        for (let i = 0; i < 3; i++) {
            let t0 = performance.now();
            const answer = JSON.parse(reg.fidelity_batch('baseline', request));
            whole.push(performance.now() - t0);
            if (answer.status !== 'success') throw new Error(`${route}: ${answer.error}`);
            const { run } = JSON.parse(reg.fidelity_batch_start('baseline', request));
            let total = 0;
            let most = 0;
            for (;;) {
                t0 = performance.now();
                const done = reg.fidelity_batch_step(run, 1);
                const took = performance.now() - t0;
                total += took;
                most = Math.max(most, took);
                if (done) break;
            }
            reg.fidelity_batch_finish(run);
            stepped.push(total);
            longest.push(most);
        }
        const ms = (xs) => xs.map((t) => `${t.toFixed(0)}`).join('/');
        console.log(`  ${route}: ${charts.length} charts: one call ${ms(whole)} ms; `
            + `stepped ${ms(stepped)} ms, longest step ${ms(longest)} ms`);
    }
}
fs.rmSync(tmp, { recursive: true, force: true });
