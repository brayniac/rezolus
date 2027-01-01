// The address bar names the window and selections the view shows after a
// route change. mithril pushes `#/<route>`, which the server viewer's
// `<base href="/">` resolves to `/#/<route>` with no query, and Back or
// Forward returns to an entry whose query is what it was when it was left.
// ui/url_state.js holds the view's keys and puts them back
// (`syncViewState`, which the router calls on each route change).
//
// The window below is a small model of a browser's location and history:
// pushState resolves its URL against a base of "/", as the server viewer's
// page does, and back()/forward() restore an entry's URL.
import { test } from 'node:test';
import assert from 'node:assert/strict';

const entries = [];
let at = -1;
const setUrl = (url) => {
    const q = url.indexOf('?');
    const h = url.indexOf('#');
    const end = (i, fallback) => (i < 0 ? fallback : i);
    window.location.pathname = url.slice(0, end(q, end(h, url.length))) || '/';
    window.location.search = q < 0 ? '' : url.slice(q, end(h, url.length));
    window.location.hash = h < 0 ? '' : url.slice(h);
};
const href = () => `${window.location.pathname}${window.location.search}${window.location.hash}`;
// A URL resolved against <base href="/">: a fragment-only one loses the query.
const resolve = (url) => (url.startsWith('#') ? `/${url}` : url);
globalThis.window = {
    location: { pathname: '/', search: '', hash: '' },
    history: {
        state: null,
        pushState(_s, _t, url) {
            entries.splice(at + 1);
            setUrl(resolve(url));
            entries.push(href());
            at = entries.length - 1;
        },
        replaceState(_s, _t, url) {
            setUrl(resolve(url));
            entries[at] = href();
        },
    },
};
const load = (url) => {
    setUrl(url);
    entries.splice(0, entries.length, href());
    at = 0;
};
const back = () => { at -= 1; setUrl(entries[at]); };
const forward = () => { at += 1; setUrl(entries[at]); };
// A click on a sidebar link, then the router's onmatch.
const click = (route) => {
    window.history.pushState(null, '', `#${route}`);
    syncViewState();
};

const {
    carryViewKeys, readViewState, writeViewState, syncViewState, clearViewState, parseViewState,
} = await import('../src/viewer/assets/lib/ui/url_state.js');

// A query string in one spelling, for comparison.
const norm = (s) => new URLSearchParams(s.replace(/^\?/, '')).toString();
const sameQuery = (actual, expected, msg) => assert.equal(norm(actual), norm(expected), msg);

const FROM = '2026-09-28T14:00:00.000Z';
const TO = '2026-09-28T14:05:00.000Z';
const from = Date.parse(FROM) / 1000;
const to = Date.parse(TO) / 1000;

test('carryViewKeys replaces the view keys and leaves the rest in place', () => {
    assert.equal(carryViewKeys('?capture=a&from=1&to=2', '?node=x'), '?capture=a&node=x');
    assert.equal(carryViewKeys('', '?from=1&to=2'), '?from=1&to=2');
    // A single chart's keys stay with the address.
    assert.equal(carryViewKeys('?fidelity=1&time=raw', '?from=1&to=2&fidelity=1'), '?fidelity=1&time=raw&from=1&to=2');
    // Unchanged: the same string back.
    const same = '?capture=a&from=1&to=2&gpu=0&gpu=1';
    assert.equal(carryViewKeys(same, '?from=1&to=2&gpu=0&gpu=1'), same);
    assert.equal(carryViewKeys('?capture=a', ''), '?capture=a');
});

test('a first load from a link keeps its range, and a click keeps it', () => {
    load(`/?from=${FROM}&to=${TO}&node=web-01#/overview`);
    const v = readViewState();
    assert.deepEqual([v.from, v.to, v.node], [from, to, 'web-01']);
    syncViewState();
    assert.equal(window.location.search, `?from=${FROM}&to=${TO}&node=web-01`, 'not erased before it is applied');
    click('/cpu');
    assert.equal(window.location.hash, '#/cpu');
    sameQuery(window.location.search, `?from=${FROM}&to=${TO}&node=web-01`);
});

test('after a zoom, a click, Back and Forward each show the view\'s window', () => {
    clearViewState();
    load('/#/overview');
    readViewState();
    // Zoomed on Overview: the entry is rewritten in place.
    writeViewState({ from, to });
    const zoomed = `?from=${FROM}&to=${TO}`;
    sameQuery(window.location.search, zoomed);
    click('/cpu');
    sameQuery(window.location.search, zoomed, 'the click kept the window');
    click('/memory');
    // Reset on Memory.
    writeViewState({ from: null, to: null });
    assert.equal(window.location.search, '');
    back();
    sameQuery(window.location.search, zoomed, 'the entry as it was left');
    syncViewState();
    assert.equal(window.location.search, '', 'Back shows the view\'s window, not the entry\'s');
    back();
    syncViewState();
    assert.equal(window.location.hash, '#/overview');
    assert.equal(window.location.search, '');
    // Zoom again, then Forward to an entry left with no window.
    writeViewState({ from, to });
    forward();
    syncViewState();
    assert.equal(window.location.hash, '#/cpu');
    sameQuery(window.location.search, zoomed);
});

test('the selections travel the same way, and a chart\'s keys stay with their entry', () => {
    clearViewState();
    load('/?capture=a.dendro#/overview');
    readViewState();
    writeViewState({ node: 'web-02', gpu: [{ vendor: 'nvidia', id: '0' }], cgroup: ['/system.slice'] });
    click('/cpu');
    const v = parseViewState(window.location.search);
    assert.equal(v.node, 'web-02');
    assert.deepEqual(v.gpu, [{ vendor: 'nvidia', id: '0' }]);
    assert.deepEqual(v.cgroup, ['/system.slice']);
    assert.ok(window.location.search.startsWith('?'));
    // The chart opened with its panel: fidelity=1 is the entry's own.
    window.history.pushState(null, '', `${window.location.search}&fidelity=1#/cpu/chart/busy`);
    syncViewState();
    assert.equal(parseViewState(window.location.search).fidelity, true);
    writeViewState({ node: 'web-03' });
    back();
    syncViewState();
    assert.equal(parseViewState(window.location.search).node, 'web-03');
    assert.equal(parseViewState(window.location.search).fidelity, false);
    forward();
    syncViewState();
    const w = parseViewState(window.location.search);
    assert.equal(w.node, 'web-03');
    assert.equal(w.fidelity, true, 'Forward to the chart keeps its panel open');
});

test('a write after a route change that did not sync keeps the window', () => {
    clearViewState();
    load('/#/overview');
    writeViewState({ from, to });
    // A route with no onmatch (the About card): nothing put the keys back.
    window.history.pushState(null, '', '#/about');
    assert.equal(window.location.search, '');
    writeViewState({ node: 'web-04' });
    const v = parseViewState(window.location.search);
    assert.deepEqual([v.from, v.to, v.node], [from, to, 'web-04']);
});

test('clearing the view state (another file) leaves nothing to put back', () => {
    load(`/?from=${FROM}&to=${TO}#/cpu`);
    readViewState();
    clearViewState();
    click('/memory');
    assert.equal(window.location.search, '');
});
