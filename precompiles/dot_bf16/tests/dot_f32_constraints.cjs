// Builds DotF32 witnesses in JS from the PIL's description, checks each call's result against an
// independent exact reference (BigInt sum, one RNE rounding), then evaluates the compiled DotF32
// air: every stage-1 polynomial constraint on every row, and, restated from the PIL, the table
// lookups, range checks, the bucket bus balance and the memory loads (stage-2 sums are not run).
// Then forges witnesses and expects each to fail.
//
//   node precompiles/dot_bf16/tests/dot_f32_constraints.cjs \
//     <dir with node_modules/pil2-compiler> <pil2-proofman std pil dir>
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const {execFileSync} = require('node:child_process');
const {createRequire} = require('node:module');

const root = path.resolve(__dirname, '../../..');
const [tools, std] = process.argv.slice(2);
const compiler = path.join(tools, 'node_modules/pil2-compiler');
const protobuf = createRequire(path.join(compiler, 'package.json'))('protobufjs');
const P = 0xffffffff00000001n;
const mod = v => ((BigInt(v) % P) + P) % P;
const big = b => (b && b.length ? BigInt('0x' + Buffer.from(b).toString('hex')) : 0n);
const inv = v => { let r = 1n, b = mod(v), e = P - 2n; if (b === 0n) return 0n; for (; e > 0n; e >>= 1n, b = b * b % P) if (e & 1n) r = r * b % P; return r; };
const floorDiv = (a, b) => (a >= 0n ? a / b : -((-a + b - 1n) / b));

fs.mkdirSync(path.join(root, 'target/pilc'), {recursive: true});
const out = path.join(root, 'target/pilc/dot_f32_test.pilout');
execFileSync('node', [path.join(compiler, 'src/pil.js'), path.join(__dirname, 'dot_f32.pil'), '-o', out,
    '-I', [path.join(root, 'precompiles'), path.join(root, 'pil'), std].join(',')], {stdio: 'ignore'});
const PilOut = protobuf.loadSync(path.join(compiler, 'src/pilout.proto')).lookupType('pilout.PilOut');
const pil = PilOut.decode(fs.readFileSync(out));
const airs = pil.airGroups[0].airs;
const airId = airs.findIndex(a => a.name === 'DotF32');
const air = airs[airId];
const table = airs[airs.findIndex(a => a.name === 'DotBf16Table')];
const cols = [];
for (const s of pil.symbols.filter(s => s.type === 3 && s.stage === 1 && s.airId === airId && s.airGroupId === 0)) {
    const len = s.lengths.reduce((a, b) => a * b, 1);
    for (let i = 0; i < len; i++) cols[s.id + i] = s.lengths.length ? `${s.name.split('.').at(-1)}[${i}]` : s.name.split('.').at(-1);
}
const W = cols.length, N = Number(air.numRows);
const col = Object.fromEntries(cols.map((n, i) => [n, i]));
const fixed = air.fixedCols.map(c => c.values.map(big));

// ---- Independent reference: the exact sum, rounded once to f32 (RNE), +0 for an exact zero ----
const decode = b => { const e = (b >>> 23) & 255, m = b & 0x7fffff; assert.notEqual(e, 255);
    return {s: b >>> 31, e, m, ee: Math.max(e, 1), hid: e ? 1 : 0, sig: BigInt(m) + (e ? 1n << 23n : 0n)}; };
function reference(x, y) {
    let S = 0n;
    x.forEach((xb, i) => { const a = decode(xb), b = decode(y[i]); const v = (a.sig * b.sig) << BigInt(a.ee + b.ee - 2); S += a.s ^ b.s ? -v : v; });
    if (S === 0n) return 0n;  // value = S·2^-298
    const neg = S < 0n, A = neg ? -S : S, top = A.toString(2).length - 1, sh = BigInt(Math.max(top - 23, 149));
    let q = A >> sh; const rem = A - (q << sh), half = 1n << (sh - 1n);
    if (rem > half || (rem === half && (q & 1n))) q++;
    const c31 = (sh - 149n) * (1n << 23n) + q;
    assert.ok(c31 < 0x7f800000n, 'test vector overflows f32');
    return (neg ? 1n << 31n : 0n) | c31;
}

// ---- Witness, from the PIL ----
const BUCKETS = 34, LIMBS = BUCKETS + 4, MIN_U = 149;
function fillCall(x, y, step, rows) {
    const words = x.length / 2, len = Math.max(words, BUCKETS);
    const sums = Array(BUCKETS).fill(0n), prods = [];
    for (let k = 0; k < words; k++) for (let j = 0; j < 2; j++) {
        const a = decode(x[2 * k + j]), b = decode(y[2 * k + j]), pos = a.ee + b.ee - 2, sig = a.sig * b.sig, p2 = 1n << BigInt(pos % 16);
        const limbs = [sig & 0xffffn, (sig >> 16n) & 0xffffn, sig >> 32n], ng = a.s ^ b.s;
        limbs.forEach((L, l) => { sums[Math.floor(pos / 16) + l] += ng ? -L * p2 : L * p2; });
        prods.push({bk: Math.floor(pos / 16), p2, limbs, ng});
    }
    const neg = sums.reduce((c, s) => floorDiv(c + s, 1n << 16n), 0n) < 0n, sgn = neg ? -1n : 1n;
    const chain = shift => { const d = [], cy = []; let c = 0n;
        for (let k = 0; k < LIMBS; k++) { const t = (sums[k] ?? 0n) * shift * sgn; const di = ((t + c) % 65536n + 65536n) % 65536n; c = (t + c - di) >> 16n; d.push(di); cy.push(c); }
        return [d, cy]; };
    const [m] = chain(1n);
    const kt = m.findLastIndex(v => v !== 0n);
    const u = kt < 0 ? MIN_U : Math.max(16 * kt + m[kt].toString(2).length - 1 - 23, MIN_U);
    const sh = 1n << BigInt(16 - u % 16), [digits, carries] = chain(sh);
    const a = Math.floor(u / 16), g = digits[a] >> 15n, gr = digits[a] & 0x7fffn, h0 = digits[a + 1], h1 = digits[a + 2];
    assert.ok(a + 3 < BUCKETS && digits.slice(a + 3).every(v => v === 0n) && carries.at(-1) === 0n);
    const sub = u === MIN_U, low = digits.slice(0, a).reduce((p, q) => p + q, 0n), st = low + gr !== 0n, ho = h0 & 1n;
    const ru = g === 1n && (st || ho === 1n);
    const c31 = BigInt(u - MIN_U) * (1n << 23n) + h0 + (h1 << 16n) + (ru ? 1n : 0n);
    const c = (neg ? 1n << 31n : 0n) | c31;
    let ls = 0n;
    for (let k = 0; k < len; k++) {
        const row = Array(W).fill(0n), put = (n, v) => { assert.ok(n in col, n); row[col[n]] = mod(v); };
        const mac = k < words;
        put('in_use', 1); put('start', k === 0 ? 1 : 0); put('end', k === len - 1 ? 1 : 0); put('mac', mac ? 1 : 0); put('call', k === 0 ? 1 : 0);
        put('step', step); put('pw', 1000 + step); put('xw', 2000 + 4096 * step); put('yw', 9000 + 4096 * step); put('idx', k); put('nr', words - Math.min(k, words));
        if (mac) {
            [x[2 * k], x[2 * k + 1], y[2 * k], y[2 * k + 1]].forEach((b, i) => { const d = decode(b);
                put(`sg[${i}]`, d.s); put(`e[${i}]`, d.e); put(`ml[${i}]`, d.m & 0xffff); put(`mh[${i}]`, d.m >>> 16); put(`ee[${i}]`, d.ee); put(`hid[${i}]`, d.hid); });
            for (let j = 0; j < 2; j++) { const p = prods[2 * k + j];
                put(`bk[${j}]`, p.bk); put(`p2[${j}]`, p.p2);
                p.limbs.forEach((L, l) => { put(`pl[${3 * j + l}]`, L); put(`v[${3 * j + l}]`, L * p.p2); put(`sv[${3 * j + l}]`, p.ng ? -L * p.p2 : L * p.p2); }); }
        }
        const sk = k < BUCKETS ? sums[k] : 0n, d = digits[k] ?? 0n, cy = carries[k] ?? 0n, cc = cy + (1n << 47n);
        put('sk', sk); put('t', sk * sh); put('d', d); put('cy', cy);
        put('cc[0]', cc & 0xffffn); put('cc[1]', (cc >> 16n) & 0xffffn); put('cc[2]', cc >> 32n);
        const zl = k < a, zg = k === a;
        if (zl) ls += d;
        put('ls', ls); put('zl', zl ? 1 : 0); put('zg', zg ? 1 : 0); put('z0', k === a + 1 ? 1 : 0); put('z1', k === a + 2 ? 1 : 0); put('zz', k > a + 2 ? 1 : 0);
        if (zg) { put('gr', gr); put('st_inv', inv(ls + gr)); }
        put('S', neg ? 1 : 0); put('G', g); put('ST', st ? 1 : 0); put('HO', ho); put('sub', sub ? 1 : 0); put('RU', ru ? 1 : 0);
        put('ua', a); put('rsh', u % 16); put('sh', sh); put('hx', h0 >> 1n); put('h1r', sub ? h1 : h1 - 128n);
        put('u_inv', inv(BigInt(u - MIN_U))); put('z_inv', inv(h0 + h1 + g + (st ? 1n : 0n)));
        put('cl[0]', c31 & 0xffffn); put('cl[1]', c31 >> 16n);
        rows.push(row);
    }
    return c;
}

// ---- Calls ----
const f32 = v => { const b = Buffer.alloc(4); b.writeFloatLE(v); return b.readUInt32LE(); };
let seed = 0x9e3779b97f4a7c15n;
const rnd = () => { seed ^= seed << 13n; seed &= (1n << 64n) - 1n; seed ^= seed >> 7n; seed ^= seed << 17n; seed &= (1n << 64n) - 1n; return Number(seed >> 11n) / 2 ** 53; };
const gauss = () => Math.sqrt(-2 * Math.log(rnd() + 1e-300)) * Math.cos(2 * Math.PI * rnd());
const vec = (n, f) => Array.from({length: n}, (_, i) => f(i));
const calls = {
    'n=4096 GPT-2-like': [vec(4096, () => f32(gauss() * 0.05)), vec(4096, () => f32(gauss()))],
    // Every product at pos = 15 (exponents 1 and 16) with full significands: the largest bucket sums and carries
    'n=4096 largest limbs (same sign)': [vec(4096, () => 0x00ffffff), vec(4096, () => 0x087fffff)],
    'n=64 mixed scales': [vec(64, i => f32((i % 2 ? 1e15 : 1e-30) * gauss())), vec(64, i => f32((i % 3 ? 1e-25 : 1e20) * gauss()))],
    'n=172 cancels to a subnormal': [[...vec(85, i => f32(1 + i)), ...vec(85, i => f32(-(1 + i))), 0x00000003, 0],
        vec(172, () => f32(1))],
    'n=2 exact zero': [[f32(3), f32(-3)], [f32(2), f32(2)]],
    'n=6 negative, rounds up a binade': [[f32(-1), f32(-1), f32(-(2 ** -24)), f32(-(2 ** -24)), f32(-(2 ** -60)), 0], [f32(1), f32(2 ** -1), f32(1), f32(1), f32(1), 0]],
};
const rows = [], starts = [], results = [];
Object.entries(calls).forEach(([name, [x, y]], i) => {
    starts.push(rows.length);
    const c = fillCall(x, y, i + 1, rows), ref = reference(x, y);
    assert.equal(c, ref, `${name}: witness 0x${c.toString(16)}, reference 0x${ref.toString(16)}`);
    results.push(`${name}: 0x${c.toString(16).padStart(8, '0')}`);
});
starts.push(rows.length);
assert.ok(rows.length < N);
while (rows.length < N) { const r = Array(W).fill(0n); r[col.start] = 1n; r[col.end] = 1n; rows.push(r); }

// ---- Evaluator: stage-1 polynomial constraints ----
const LATER = Symbol();
function failures(rows) {
    const failed = new Set();
    for (let r = 0; r < N; r++) {
        const cache = [];
        const op = o => {
            if (o.constant) return big(o.constant.value);
            if (o.expression) return ex(o.expression.idx);
            if (o.fixedCol) return fixed[o.fixedCol.idx][(r + o.fixedCol.rowOffset + N) % N];
            if (o.witnessCol) { if (o.witnessCol.stage !== 1) throw LATER; return rows[(r + o.witnessCol.rowOffset + N) % N][o.witnessCol.colIdx]; }
            throw LATER;
        };
        const ex = i => {
            if (cache[i] !== undefined) return cache[i];
            const e = air.expressions[i];
            const v = e.add ? op(e.add.lhs) + op(e.add.rhs) : e.sub ? op(e.sub.lhs) - op(e.sub.rhs)
                : e.mul ? op(e.mul.lhs) * op(e.mul.rhs) : e.neg ? -op(e.neg.value) : (() => { throw new Error('op'); })();
            return (cache[i] = mod(v));
        };
        for (const c of air.constraints) {
            const k = c.everyRow ?? c.firstRow ?? c.lastRow;
            if ((c.firstRow && r !== 0) || (c.lastRow && r !== N - 1)) continue;
            try { if (ex(k.expressionIdx.idx) !== 0n) failed.add(k.debugLine); } catch (e) { if (e !== LATER) throw e; }
        }
    }
    return [...failed];
}

// ---- Restated lookups, ranges and the bucket bus ----
const tableRows = new Set(table.fixedCols[0].values.map((_, i) => table.fixedCols.slice(0, 4).map(c => big(c.values[i])).join(',')));
function busFailures(rows) {
    const bad = [], g = (row, n) => row[col[n]], inRange = (v, max) => v >= 0n && v <= BigInt(max), bucket = new Map();
    const add = (k, v) => bucket.set(k, mod((bucket.get(k) ?? 0n) + v));
    rows.forEach((row, r) => {
        const on = g(row, 'in_use') === 1n, call = g(row, 'call') === 1n, mac = g(row, 'mac') === 1n;
        if (mac) {
            for (let i = 0; i < 4; i++) {
                if (!tableRows.has(`0,${g(row, `e[${i}]`)},${g(row, `ee[${i}]`)},${g(row, `hid[${i}]`)}`)) bad.push(`exp lookup row ${r}`);
                if (!inRange(g(row, `ml[${i}]`), 65535) || !inRange(g(row, `mh[${i}]`), 127)) bad.push(`mantissa range row ${r}`);
            }
            for (let j = 0; j < 2; j++) {
                const pos = mod(g(row, `ee[${j}]`) + g(row, `ee[${2 + j}]`) - 2n);
                if (!tableRows.has(`1,${pos},${g(row, `bk[${j}]`)},${g(row, `p2[${j}]`)}`)) bad.push(`pos lookup row ${r}`);
                for (let l = 0; l < 3; l++) {
                    if (!inRange(g(row, `pl[${3 * j + l}]`), 65535)) bad.push(`limb range row ${r}`);
                    add(`${g(row, 'step')},${mod(g(row, `bk[${j}]`) + BigInt(l))}`, g(row, `sv[${3 * j + l}]`));
                }
            }
        }
        if (on) {
            add(`${g(row, 'step')},${g(row, 'idx')}`, -g(row, 'sk'));
            for (const n of ['d', 'cc[0]', 'cc[1]', 'cc[2]']) if (!inRange(g(row, n), 65535)) bad.push(`${n} range row ${r}`);
        }
        if (g(row, 'zg') === 1n && !inRange(g(row, 'gr'), 32767)) bad.push(`gr range row ${r}`);
        if (call) {
            if (!tableRows.has(`2,${g(row, 'rsh')},${g(row, 'sh')},0`)) bad.push(`shift lookup row ${r}`);
            const u = 16n * g(row, 'ua') + g(row, 'rsh');
            if (!inRange(u - 149n, 255) || !inRange(128n * (1n - g(row, 'sub')) + g(row, 'h1r'), 255)) bad.push('rounding window range');
            for (const [n, max] of [['hx', 32767], ['h1r', 255], ['cl[0]', 65535], ['cl[1]', 0x7f7f]]) if (!inRange(g(row, n), max)) bad.push(`${n} range row ${r}`);
            if (!inRange(g(row, 'nr') - 1n, 2047)) bad.push(`nr range row ${r}`);
        }
    });
    for (const [k, v] of bucket) if (v !== 0n) bad.push(`bucket ${k} unbalanced`);
    return bad;
}
// The memory loads of the PIL (with_bus): a forged witness must load what memory holds
function loads(rows) {
    const m = new Map(), g = (row, n) => row[col[n]];
    const val = (row, i) => g(row, `sg[${i}]`) * 2n ** 31n + g(row, `e[${i}]`) * 2n ** 23n + g(row, `mh[${i}]`) * 2n ** 16n + g(row, `ml[${i}]`);
    rows.forEach(row => {
        const s = g(row, 'step');
        if (g(row, 'call') === 1n) m.set(`${s},n`, mod(2n * g(row, 'nr')));
        if (g(row, 'mac') === 1n) {
            m.set(`${s},x${mod(g(row, 'xw') + g(row, 'idx'))}`, [val(row, 0), val(row, 1)].join());
            m.set(`${s},y${mod(g(row, 'yw') + g(row, 'idx'))}`, [val(row, 2), val(row, 3)].join());
        }
    });
    return m;
}
const memory = loads(rows);
const memFailures = rs => [...loads(rs)].filter(([k, v]) => memory.get(k) !== v).map(([k]) => `load ${k}`);

assert.deepEqual(failures(rows), []);
assert.deepEqual(busFailures(rows), []);

// The calls for the Rust state machine; when its rows exist, they must equal this witness's
// (cargo test -p zisk-precomp-dot-bf16 write_rows_for_the_constraint_check -- --ignored)
fs.writeFileSync(path.join(root, 'target/pilc/dot_f32_calls.txt'),
    Object.values(calls).map(([x, y], i) => [i + 1, ...x, ...y].join(' ')).join('\n') + '\n');
const rustRows = path.join(root, 'target/pilc/dot_f32_rust_rows.txt');
if (process.env.DOT_F32_RUST_ROWS) {
    const rust = fs.readFileSync(rustRows, 'utf8').trim().split('\n').map(l => l.split(',').map(BigInt));
    assert.equal(rust.length, starts.at(-1));
    rust.forEach((row, r) => assert.deepEqual(row, rows[r], `Rust row ${r} differs`));
    console.log(`Rust state machine: ${rust.length} rows equal this witness`);
}
console.log(`honest: ${N} rows x ${W} columns, ${starts.length - 1} calls\n  ${results.join('\n  ')}`);

// ---- Forgeries ----
const honest = () => rows.map(r => r.slice());
const over = (i, f) => (rs => { for (let r = starts[i]; r < starts[i + 1]; r++) f(rs[r], r - starts[i]); return rs; })(honest());
const set = (row, n, v) => { row[col[n]] = mod(v); };
const ua0 = Number(rows[0][col.ua]);
const forgeries = {
    'result + 1 ulp (RU flipped)': over(0, r => set(r, 'RU', 1n - r[col.RU])),
    'H low + 1': over(0, r => set(r, 'hx', r[col.hx] + 1n)),
    'sign flipped': over(0, r => set(r, 'S', 1n - r[col.S])),
    'window one limb up': over(0, r => set(r, 'ua', BigInt(ua0 + 1))),
    'guard bit flipped': over(0, r => set(r, 'G', 1n - r[col.G])),
    'sticky claimed clear': over(1, r => set(r, 'ST', 0n)),
    'bucket sum off by one': over(0, (r, k) => { if (k === 3) { set(r, 'sk', r[col.sk] + 1n); set(r, 't', r[col.t] + r[col.sh]); } }),
    'limb carried into the next limb (out of range)': over(0, (r, k) => { if (k === 5) { set(r, 'pl[0]', r[col['pl[0]']] + 65536n); set(r, 'pl[1]', r[col['pl[1]']] - 1n);
        for (const l of [0, 1]) { set(r, `v[${l}]`, r[col[`pl[${l}]`]] * r[col['p2[0]']]); set(r, `sv[${l}]`, r[col[`v[${l}]`]] * (1n - 2n * ((r[col['sg[0]']] + r[col['sg[2]']]) % 2n))); } } }),
    'product limb off by one': over(0, (r, k) => { if (k === 7) set(r, 'pl[4]', r[col['pl[4]']] + 1n); }),
    'product into the wrong bucket': over(0, (r, k) => { if (k === 9) { set(r, 'bk[0]', r[col['bk[0]']] + 1n); } }),
    'operand mantissa changed': over(2, (r, k) => { if (k === 3) set(r, 'ml[1]', r[col['ml[1]']] ^ 1n); }),
    'operand sign and its products flipped': over(2, (r, k) => { if (k === 3) { set(r, 'sg[2]', 1n - r[col['sg[2]']]); for (let l = 0; l < 3; l++) set(r, `sv[${l}]`, -r[col[`sv[${l}]`]]); } }),
    'exponent 255 (NaN)': over(0, (r, k) => { if (k === 9) { set(r, 'e[2]', 255n); set(r, 'ee[2]', 255n); } }),
    'n claimed + 2': over(0, r => set(r, 'nr', r[col.nr] + 1n)),
    'call ends early': over(0, (r, k) => { if (k === 100) set(r, 'end', 1n); }),
    'digit above the window': over(0, (r, k) => { if (k === ua0 + 3) set(r, 'd', 1n); }),
    'exact zero claimed negative': over(4, r => set(r, 'S', 1n)),
    'subnormal claimed normal': over(3, r => set(r, 'sub', 0n)),
    'largest call: carry off by one': over(1, (r, k) => { if (k === 2) set(r, 'cy', r[col.cy] + 1n); }),
};
for (const [what, rs] of Object.entries(forgeries)) {
    const f = failures(rs), b = busFailures(rs), m = memFailures(rs);
    assert.ok(f.length + b.length + m.length > 0, `accepted forgery: ${what}`);
    console.log(`rejected: ${what} (${f.length} constraints, ${b.length} lookups/ranges/bus, ${m.length} loads)`);
}
console.log(`dot_f32 constraints: ${air.constraints.length} checked on ${N} rows, ${Object.keys(forgeries).length} forgeries rejected`);
