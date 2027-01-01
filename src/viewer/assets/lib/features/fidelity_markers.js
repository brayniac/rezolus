// The dashboard's fidelity markers: a chart whose samples it shows badly
// (dashboard::fidelity verdict `degraded`) gets a marker in its header.
// Hovering it gives the Fidelity panel's headline and reasons, in the
// panel's words (fidelity_panel.js `fidelityText`); clicking it opens the
// expanded chart with the panel open (`#/<section>/chart/<id>`, with
// `fidelity=1` in the query string, ui/url_state.js).
//
// A page asks once for all of its charts (`POST /api/v1/fidelity_batch` on
// the server; on the static site, WasmCaptureRegistry's
// `fidelity_batch_start`, then `fidelity_batch_step` a chart at a time,
// yielding the page's thread between slices, `fidelity_batch_finish`, and
// `fidelity_batch_cancel` when aborted): each chart's query with the range,
// step and budget it was fetched with (data.js `chartQueryParams`), the
// page's shared range and step given once. The same request is not sent
// twice, so a page is asked about once, and once more after a zoom or a
// step change, which change what was fetched. An answer is dropped as soon
// as its page's charts are fetched again (app.js), and a page left before
// its answer came aborts its request.

import { fidelityText } from './fidelity_panel.js';
import { applyViewState } from '../ui/url_state.js';

const rangeKey = (p) => `${p.start}|${p.end}|${p.step}`;

// The body of one page's request (dashboard::fidelity::BatchRequest) for
// `charts`, `[{ id, params }]` with `params` as chartQueryParams gives
// them (and zoomedParams narrows them). The page's range and step are the
// ones most charts share; a chart names its own only where they differ.
// null when no chart has a query.
export const batchRequest = (charts) => {
    const usable = (charts || []).filter((c) => c && c.id != null && c.params && c.params.query);
    if (usable.length === 0) return null;
    const counts = new Map();
    for (const { params } of usable) {
        const k = rangeKey(params);
        counts.set(k, (counts.get(k) || 0) + 1);
    }
    let shared = null;
    let most = 0;
    for (const { params } of usable) {
        const n = counts.get(rangeKey(params));
        if (n > most) {
            most = n;
            shared = params;
        }
    }
    const { start, end, step } = shared;
    return {
        start,
        end,
        step,
        charts: usable.map(({ id, params }) => {
            const c = { id: String(id), query: params.query };
            const scope = Array.isArray(params.scope) ? params.scope.join(',') : params.scope;
            if (scope != null && scope !== '') c.scope = scope;
            if (params.points) c.points = params.points;
            if (params.rateMode && params.rateMode !== 'grid') c.rate_mode = params.rateMode;
            if (params.start !== start) c.start = params.start;
            if (params.end !== end) c.end = params.end;
            if (params.step !== step) c.step = params.step;
            if (params.drawnStart != null) c.drawn_start = params.drawnStart;
            if (params.drawnEnd != null) c.drawn_end = params.drawnEnd;
            return c;
        }),
    };
};

// The verdicts of each page's charts, by route. `fetchBatch(body, signal)`
// sends one request and resolves to `{ status, data: [answer] }`, each
// answer `{ id, status, data }` as the backend gives it.
export class PageFidelity {
    constructor(fetchBatch, onChange = () => {}) {
        this.fetchBatch = fetchBatch;
        this.onChange = onChange;
        this.pages = new Map();
    }

    // Ask about `charts` (as for batchRequest) of the page at `route`,
    // unless the last request for that page was the same. The markers of
    // the page's last answer are dropped when the request differs, so a
    // marker never describes another range. Resolves when the answer is in.
    request(route, charts) {
        const body = batchRequest(charts);
        const key = body ? JSON.stringify(body) : null;
        const page = this.pages.get(route);
        if (page && page.key === key) return page.done;
        if (page?.controller) page.controller.abort();
        const entry = { key, byId: new Map(), controller: null, done: Promise.resolve() };
        this.pages.set(route, entry);
        if (page && page.byId.size > 0) this.onChange();
        if (!body) return entry.done;
        const controller = typeof AbortController !== 'undefined' ? new AbortController() : null;
        entry.controller = controller;
        entry.done = Promise.resolve()
            .then(() => this.fetchBatch(body, controller?.signal))
            .then((res) => {
                if (this.pages.get(route) !== entry) return;
                entry.controller = null;
                if (!res || res.status !== 'success' || !Array.isArray(res.data)) {
                    if (res?.error) console.warn(`[fidelity] ${route}: ${res.error}`);
                    return;
                }
                for (const a of res.data) {
                    if (a && a.status === 'success' && a.data) entry.byId.set(String(a.id), a.data);
                }
                this.onChange();
            }, (e) => {
                if (this.pages.get(route) !== entry || e?.name === 'AbortError') return;
                entry.controller = null;
                // Asked again on the next load of the page.
                entry.key = null;
                console.warn(`[fidelity] ${route}: ${e?.message || e}`);
            });
        return entry.done;
    }

    // The `Fidelity` of chart `id` on the page at `route`, or null.
    get(route, id) {
        return this.pages.get(route)?.byId.get(String(id)) ?? null;
    }

    // Forget the answer for each page whose route `drop` accepts:
    // its charts are being fetched again, so the answer would describe what
    // they showed before. An answer still on its way is dropped too.
    dropWhere(drop) {
        for (const [route, page] of Array.from(this.pages)) {
            if (!drop(route)) continue;
            page.controller?.abort();
            this.pages.delete(route);
        }
    }

    // Forget the answer for the page at `route`.
    drop(route) {
        this.dropWhere((r) => r === route);
    }

    // The page at `route` is being entered: a request of any other page not
    // answered yet is aborted, and that page asked again when it is next
    // entered. Answers already in are kept.
    leave(route) {
        this.dropWhere((r) => r !== route && this.pages.get(r).controller != null);
    }

    // Forget every page (another recording, another comparison, another
    // step).
    clear() {
        for (const page of this.pages.values()) page.controller?.abort();
        this.pages.clear();
    }
}

// The marker's text: the panel's headline and reasons, one per line.
export const markerText = (f) => {
    const t = fidelityText(f);
    return [t.headline, ...t.reasons].join('\n');
};

// The link the marker opens: the expanded chart, with its Fidelity panel
// open (`fidelity=1` in the query string, beside the view's other keys).
export const fidelityHref = (sectionRoute, id, search = '', prefix = '#') => {
    const query = applyViewState(search, { fidelity: true });
    return `${query}${prefix}${sectionRoute}/chart/${encodeURIComponent(id)}`;
};

const MARKER_ICON_PATH = 'M8 1.5 15 14.5H1L8 1.5Zm0 4a.75.75 0 0 0-.75.75v3.5a.75.75 0 0 0 1.5 0v-3.5A.75.75 0 0 0 8 5.5Zm0 6.25a.9.9 0 1 0 0 1.8.9.9 0 0 0 0-1.8Z';

// The marker for chart `spec` on the page at `sectionRoute`, or null when
// its verdict is not `degraded` (faithful, unknown, or not answered yet).
export const fidelityMarker = (pageFidelity, sectionRoute, spec) => {
    const id = spec?.opts?.id;
    if (!pageFidelity || id == null || !spec.promql_query) return null;
    const f = pageFidelity.get(sectionRoute, id);
    if (!f || f.verdict !== 'degraded') return null;
    const hasWindow = typeof window !== 'undefined' && window.location;
    const search = hasWindow ? window.location.search : '';
    const prefix = (typeof m !== 'undefined' && m.route && m.route.prefix) || '#';
    const text = markerText(f);
    return m('a.chart-fidelity-marker', {
        href: fidelityHref(sectionRoute, id, search, prefix),
        target: '_blank',
        title: text,
        'aria-label': `Fidelity: ${text}`,
        onclick: (e) => e.stopPropagation(),
    }, [
        m('svg', { width: 12, height: 12, viewBox: '0 0 16 16', fill: 'currentColor', 'aria-hidden': 'true' },
            m('path', { d: MARKER_ICON_PATH, 'fill-rule': 'evenodd' })),
        m('span', 'Fidelity'),
    ]);
};
