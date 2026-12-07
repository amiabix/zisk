// Checks the witness the Rust state machine writes (`write_witness_for_the_constraint_check`)
// against the compiled DotBf16 air: every polynomial constraint of stage 1 on every row, and,
// restated here from the PIL, the table lookups, range checks, the bucket bus balance and the
// memory loads (the stage-2 sums this evaluator does not run; the memory is the honest witness's
// loads). Then forges witnesses, on long and short calls, and expects each to fail.
//
//   cargo test -p zisk-precomp-dot-bf16 write_witness
//   node precompiles/dot_bf16/tests/dot_bf16_constraints.cjs \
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

const out = path.join(root, 'target/pilc/dot_bf16_test.pilout');
execFileSync('node', [path.join(compiler, 'src/pil.js'), path.join(__dirname, 'dot_bf16.pil'), '-o', out,
    '-I', [path.join(root, 'precompiles'), path.join(root, 'pil'), std].join(',')], {stdio: 'ignore'});
const PilOut = protobuf.loadSync(path.join(compiler, 'src/pilout.proto')).lookupType('pilout.PilOut');
const pil = PilOut.decode(fs.readFileSync(out));
const airs = pil.airGroups[0].airs;
const airId = airs.findIndex(a => a.name === 'DotBf16');
const air = airs[airId];
const table = airs[airs.findIndex(a => a.name === 'DotBf16Table')];

// Column names in stage-1 order
const cols = [];
for (const s of pil.symbols.filter(s => s.type === 3 && s.stage === 1 && s.airId === airId && s.airGroupId === 0)) {
    const len = s.lengths.reduce((a, b) => a * b, 1);
    for (let i = 0; i < len; i++) cols[s.id + i] = s.lengths.length ? `${s.name.split('.').at(-1)}[${i}]` : s.name.split('.').at(-1);
}
const W = JSON.parse(fs.readFileSync(path.join(root, 'target/pilc/dot_bf16_witness.json')));
assert.equal(cols.length, W.width);
const N = W.rows.length / W.width;
const col = Object.fromEntries(cols.map((n, i) => [n, i]));
const fixed = air.fixedCols.map(c => c.values.map(big));

// Stage-1 polynomial constraints; those with stage-2 or air values are the bus sums, skipped.
const LATER = Symbol();
function failures(rows) {
    const failed = new Set();
    for (let r = 0; r < N; r++) {
        const cache = [];
        const op = o => {
            if (o.constant) return big(o.constant.value);
            if (o.expression) return ex(o.expression.idx);
            if (o.fixedCol) return fixed[o.fixedCol.idx][(r + o.fixedCol.rowOffset + N) % N];
            if (o.witnessCol) {
                if (o.witnessCol.stage !== 1) throw LATER;
                return rows[(r + o.witnessCol.rowOffset + N) % N][o.witnessCol.colIdx];
            }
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

// The table, the lookups and range checks of the PIL, and the bucket bus
// KIND, KEY, V0, V1 are the table's first fixed columns; the std adds its own after them
const tableRows = new Set(table.fixedCols[0].values.map((_, i) => table.fixedCols.slice(0, 4).map(c => big(c.values[i])).join(',')));
assert.equal(tableRows.size, 255 + 512 + 16);
function busFailures(rows) {
    const bad = [];
    const g = (row, n) => row[col[n]];
    const inRange = (v, max) => v >= 0n && v <= BigInt(max);
    const bucket = new Map();
    const add = (k, v) => bucket.set(k, mod((bucket.get(k) ?? 0n) + v));
    rows.forEach((row, r) => {
        const on = g(row, 'in_use') === 1n, call = g(row, 'call') === 1n, mac = g(row, 'mac') === 1n;
        if (mac) {
            for (let i = 0; i < 8; i++) {
                if (!tableRows.has(`0,${g(row, `e[${i}]`)},${g(row, `ee[${i}]`)},${g(row, `hid[${i}]`)}`)) bad.push(`exp lookup row ${r}`);
                if (!inRange(g(row, `m[${i}]`), 127)) bad.push(`m range row ${r}`);
            }
            for (let j = 0; j < 4; j++) {
                const pos = mod(g(row, `ee[${j}]`) + g(row, `ee[${4 + j}]`) - 2n);
                if (!tableRows.has(`1,${pos},${g(row, `bk[${j}]`)},${g(row, `p2[${j}]`)}`)) bad.push(`pos lookup row ${r}`);
                add(`${g(row, 'step')},${g(row, `bk[${j}]`)}`, g(row, `sv[${j}]`));
            }
        }
        if (on) {
            add(`${g(row, 'step')},${g(row, 'idx')}`, -g(row, 'sk'));
            for (const [n, max] of [['d', 65535], ['cc[0]', 65535], ['cc[1]', 65535], ['cc[2]', 8191]])
                if (!inRange(g(row, n), max)) bad.push(`${n} range row ${r}`);
        }
        if (g(row, 'zg') === 1n && !inRange(g(row, 'gr'), 32767)) bad.push(`gr range row ${r}`);
        if (call) {
            if (!tableRows.has(`2,${g(row, 'rsh')},${g(row, 'sh')},0`)) bad.push(`shift lookup row ${r}`);
            const u = 16n * g(row, 'ua') + g(row, 'rsh');
            if (!inRange(u - 117n, 255) || !inRange(128n * (1n - g(row, 'sub')) + g(row, 'h1r'), 255)) bad.push('rounding window range');
            for (const [n, max] of [['hx', 32767], ['h1r', 255], ['cl[0]', 65535], ['cl[1]', 0x7f7f]])
                if (!inRange(g(row, n), max)) bad.push(`${n} range row ${r}`);
            if (!inRange(g(row, 'nr') - 1n, 1023)) bad.push(`nr range row ${r}`);
        }
    });
    for (const [k, v] of bucket) if (v !== 0n) bad.push(`bucket ${k} unbalanced`);
    return bad;
}

// The memory loads of the PIL (with_bus): [step, addr] -> value, n at the call row and one word of
// x and y per mac row. A forged witness must load what the honest one loaded, as memory holds it.
function loads(rows) {
    const m = new Map();
    const g = (row, n) => row[col[n]];
    const word = (row, o) => [0, 1, 2, 3].reduce((w, j) => w + (g(row, `sg[${o + j}]`) * 2n ** 15n
        + g(row, `e[${o + j}]`) * 2n ** 7n + g(row, `m[${o + j}]`)) * 2n ** (16n * BigInt(j)), 0n);
    rows.forEach(row => {
        const s = g(row, 'step');
        if (g(row, 'call') === 1n) m.set(`${s},n`, mod(4n * g(row, 'nr')));
        if (g(row, 'mac') === 1n) {
            m.set(`${s},x${mod(g(row, 'xw') + g(row, 'idx'))}`, word(row, 0));
            m.set(`${s},y${mod(g(row, 'yw') + g(row, 'idx'))}`, word(row, 4));
        }
    });
    return m;
}

const honest = () => Array.from({length: N}, (_, r) => W.rows.slice(r * W.width, (r + 1) * W.width).map(BigInt));
const rows = honest();
const memory = loads(rows);
function memFailures(rows) {
    const bad = [];
    for (const [k, v] of loads(rows)) if (memory.get(k) !== v) bad.push(`load ${k}`);
    return bad;
}
assert.deepEqual(failures(rows), []);
assert.deepEqual(busFailures(rows), []);
const c = r => mod(rows[r][col.S] * 2n ** 31n + (16n * rows[r][col.ua] + rows[r][col.rsh] - 117n) * 2n ** 23n
    + 2n * rows[r][col.hx] + rows[r][col.HO] + 2n ** 16n * (128n * (1n - rows[r][col.sub]) + rows[r][col.h1r]) + rows[r][col.RU]);
const starts = W.starts;
const ns = starts.map(s => 4n * rows[s][col.nr]);
assert.deepEqual(ns, [2560n, 64n, 172n, 64n, 2560n]);
console.log(`honest: ${N} rows, calls n=${ns.join(',')} at rows ${starts.join(',')}, results ${starts.map(r => '0x' + c(r).toString(16)).join(' ')}`);

// Rows past a short call's vectors neither read nor add: a product there that satisfies every
// polynomial constraint, in a bucket the call uses, changes no lookup, bucket sum or load
{
    const rs = honest();
    const bk = rows[starts[1]][col['bk[0]']];
    for (let r = starts[1] + 16; r < starts[2]; r++) {
        const p = rs[r], put = (n, v) => { p[col[n]] = mod(v); };
        put('e[0]', 130n); put('ee[0]', 130n); put('hid[0]', 1n); put('m[0]', 5n);
        put('e[4]', 120n); put('ee[4]', 120n); put('hid[4]', 1n); put('m[4]', 3n);
        put('bk[0]', bk); put('p2[0]', 8n); put('v[0]', 133n * 131n * 8n); put('sv[0]', 133n * 131n * 8n);
    }
    assert.deepEqual([...failures(rs), ...busFailures(rs), ...memFailures(rs)], [], 'an inactive row contributed');
}

// Forgeries, each must break a constraint, a lookup, a range, the bucket bus or a memory load.
// `over(i, f)` forges call i (0: n = 2560, 1: n = 64, 2: n = 172).
const over = (i, f) => (rs => { for (let r = starts[i]; r < starts[i + 1]; r++) f(rs[r], r - starts[i]); return rs; })(honest());
const call = f => over(0, f);
const set = (row, n, v) => { row[col[n]] = mod(v); };
const guard = Number(rows[0][col.ua]);
const sguard = Number(rows[starts[1]][col.ua]);
const forgeries = {
    // Short calls: length, operands, result
    'short: n claimed 68 (one more mac row)': over(1, (r, k) => { if (k <= 16) set(r, 'nr', r[col.nr] + 1n); if (k === 16) set(r, 'mac', 1n); }),
    'short: n claimed 60 (one fewer mac row)': over(1, (r, k) => { if (k <= 15) set(r, 'nr', r[col.nr] - 1n); if (k === 15) set(r, 'mac', 0n); }),
    'short: nr shifted, mac rows kept': over(1, r => set(r, 'nr', r[col.nr] + 1n)),
    'short: a mac row after the vectors': over(1, (r, k) => { if (k === 20) set(r, 'mac', 1n); }),
    'short: operand mantissa changed': over(1, (r, k) => { if (k === 3) set(r, 'm[1]', r[col['m[1]']] ^ 1n); }),
    'short: operand and its product changed': over(1, (r, k) => { if (k === 3) { set(r, 'sg[4]', 1n - r[col['sg[4]']]); set(r, 'sv[0]', -r[col['sv[0]']]); } }),
    'short: words read out of order': over(1, (r, k) => { if (k === 2) set(r, 'idx', 3n); if (k === 3) set(r, 'idx', 2n); }),
    'short: result + 1 ulp': over(1, r => set(r, 'RU', 1n - r[col.RU])),
    'short: H low + 1': over(1, r => set(r, 'hx', r[col.hx] + 1n)),
    'short: sign flipped': over(1, r => set(r, 'S', 1n - r[col.S])),
    'short: window one limb up': over(1, r => set(r, 'ua', BigInt(sguard + 1))),
    'short: bucket sum off by one': over(1, (r, k) => { if (k === 3) { set(r, 'sk', r[col.sk] + 1n); set(r, 't', r[col.t] + r[col.sh]); } }),
    'short: ends before its last mac row': over(1, (r, k) => { if (k === 10) set(r, 'end', 1n); if (k === 11) set(r, 'start', 1n); }),
    'n=172: last word dropped': over(2, (r, k) => { if (k <= 42) set(r, 'nr', r[col.nr] - 1n); if (k === 42) set(r, 'mac', 0n); }),
    'n=172: result - 1 ulp': over(2, r => set(r, 'hx', r[col.hx] - 1n)),
    // The long call
    'result + 1 ulp (RU set)': call(r => set(r, 'RU', 1n - r[col.RU])),
    'sign flipped': call(r => set(r, 'S', 1n - r[col.S])),
    'window one limb up': call((r, k) => { set(r, 'ua', BigInt(guard + 1)); }),
    'H low + 1': call(r => set(r, 'hx', r[col.hx] + 1n)),
    'guard bit flipped': call(r => set(r, 'G', 1n - r[col.G])),
    'sticky claimed clear': call(r => set(r, 'ST', 0n)),
    'bucket sum off by one': call((r, k) => { if (k === 3) { set(r, 'sk', r[col.sk] + 1n); set(r, 't', r[col.t] + r[col.sh]); } }),
    'product value off by one': call((r, k) => { if (k === 5) set(r, 'v[0]', r[col['v[0]']] + 1n); }),
    'exponent 255 (NaN)': call((r, k) => { if (k === 9) { set(r, 'e[2]', 255n); set(r, 'ee[2]', 255n); } }),
    'call ends early': call((r, k) => { if (k === 100) { set(r, 'end', 1n); } }),
    'digit above the window': call((r, k) => { if (k === guard + 3) set(r, 'd', 1n); }),
    'not in use mid-call': call((r, k) => { if (k >= 320) set(r, 'in_use', 0n); }),
    'long: n claimed 2564': call(r => set(r, 'nr', r[col.nr] + 1n)),
};
for (const [what, rs] of Object.entries(forgeries)) {
    const f = failures(rs), b = busFailures(rs), m = memFailures(rs);
    assert.ok(f.length + b.length + m.length > 0, `accepted forgery: ${what}`);
    console.log(`rejected: ${what} (${f.length} constraints, ${b.length} lookups/ranges/bus, ${m.length} loads)`);
}
console.log(`dot_bf16 constraints: ${air.constraints.length} checked on ${N} rows, ${Object.keys(forgeries).length} forgeries rejected`);
