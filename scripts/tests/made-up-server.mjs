// A build server made up for the tests, on localhost: the answers of the real one's HTTP API as far
// as gateware-build.mjs uses them, written after the answer to a real build of the release design.
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { sha256 } from '../gateware-build.mjs';

export const TOKEN = 'made-up-token-0123456789abcdef';
/** Pins of a made-up design, so that a new design in gateware/release.json changes no test. */
export const PINS = {
  project: 'team/project', git_url: 'https://example.invalid/team/project.git',
  script: 'gateware/made/build_made.tcl', top: 'made_top', interface: 3, suite: 'PDS_2024.2-SP2', seeds: 1,
  bitstream: { name: 'made_top.bin', bytes: 5000 },
  clocks: { slow_clk: 20, logic_clk: 10, word_clk: 8, link_clk: 8.333 },
  usage_percent: { LUT: 70 },
  criticals: [
    { code: 'Place-2028', count: 2, texts: ['The clock driver is far away.'] },
    { code: 'Editor-2022', count: 1, texts: ['Ports have default values.'] },
  ],
};
export const BITSTREAM = Buffer.alloc(PINS.bitstream.bytes, 'made up, not a bitstream ');

const SCRIPT = `set here [file normalize [file dirname [info script]]]
add_design "$here/rtl/top.v"
add_design "$here/../part/rtl/part.v"
add_constraint "$here/constraints/top.fdc"
compile -top_module ${PINS.top}
gen_bit_stream -create_bin_file
`;

/** A repository with a small design under the real pins. `commit(files)` commits changes to it. */
export function repository(t) {
  const root = mkdtempSync(join(tmpdir(), 'logica-gateware-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const git = (...args) => execFileSync('git', ['-C', root, '-c', 'user.name=t', '-c', 'user.email=t@example.invalid', '-c', 'commit.gpgsign=false', ...args], { encoding: 'utf8' }).trim();
  git('init', '-q');
  const commit = (files) => {
    for (const [path, content] of Object.entries(files)) {
      mkdirSync(join(root, dirname(path)), { recursive: true });
      if (content === null) rmSync(join(root, path));
      else writeFileSync(join(root, path), content);
    }
    git('add', '-A');
    git('commit', '-q', '--allow-empty', '-m', 'change');
    return git('rev-parse', 'HEAD');
  };
  const first = commit({
    'gateware/release.json': JSON.stringify(PINS),
    [PINS.script]: SCRIPT,
    'gateware/made/rtl/top.v': 'module made_top; endmodule\n',
    'gateware/part/rtl/part.v': 'module part; endmodule\n',
    'gateware/made/constraints/top.fdc': 'create_clock\n',
  });
  return { root, commit, first, script: SCRIPT };
}

/** The answer for a build that passes. */
export function goodBuild(commit, id = 17) {
  return {
    id, kind: 'build', state: 'succeeded', exit_code: 0, error: '', cancel_requested: false, files_removed: false,
    source: { kind: 'git', git_url: PINS.git_url, git_ref: commit, commit },
    build_script: PINS.script, seeds: PINS.seeds, stop_when_met: false,
    requested_version: PINS.suite, pds_version: PINS.suite, pds_version_source: 'request',
    artifacts: [
      { id: 40, name: 'gateware/made/generate_bitstream/made_top.sbit', size: 9, sha256: sha256('sbit') },
      { id: 41, name: `gateware/made/generate_bitstream/${PINS.bitstream.name}`, size: BITSTREAM.length, sha256: sha256(BITSTREAM) },
    ],
    stats: {
      seeds: null, failure: null,
      timing: {
        met: true, wns_ps: 936, whs_ps: 187, source: 'report', design: PINS.top, crossings: [],
        clocks: Object.entries(PINS.clocks).map(([name, period_ns]) => ({ name, period_ns, setup_ps: 936, hold_ps: 187, failing: 0 })),
        paths: [{ clock: 'link_clk', kind: 'setup', slack_ps: 936, met: true }],
      },
      usage: [{ name: 'LUT', used: 8761, available: 17536, percent: 50 }],
      messages: {
        errors: 0, criticals: 3, warnings: 2465,
        groups: [
          ...PINS.criticals.map(({ code, count, texts }) => ({
            severity: 'critical', code, count, examples: Array.from({ length: count }, (_, i) => ({ text: texts[i % texts.length], file: null, line: null })),
          })),
          { severity: 'warning', code: 'Public-4008', count: 731, examples: [] },
        ],
      },
    },
  };
}

/**
 * The server. `answers` replaces the answer to a request, by "METHOD path": a value to send as JSON,
 * or a function (response, how often it was asked) that answers by itself.
 */
export async function server(t, answers = {}) {
  const asked = [];
  const submitted = [];
  const standard = {
    'GET /api/status': { runners_online: 1, queued: 0 },
    'POST /api/builds': { id: 17, state: 'queued' },
    'POST /api/builds/17/cancel': { id: 17, state: 'cancelled' },
    'GET /api/builds/17': (res) => send(res, 200, goodBuild(submitted.at(-1)?.git_ref)),
    'GET /api/builds/17/artifacts/41': (res) => res.end(BITSTREAM),
  };
  const http = createServer(async (req, res) => {
    const name = `${req.method} ${req.url}`;
    let body = '';
    for await (const chunk of req) body += chunk;
    asked.push(name);
    if (req.headers.authorization !== `Bearer ${TOKEN}`) return send(res, 401, { detail: 'unknown token' });
    if (name === 'POST /api/builds') submitted.push(JSON.parse(body));
    const answer = answers[name] ?? standard[name];
    if (typeof answer === 'function') return answer(res, asked.filter((a) => a === name).length, submitted.at(-1));
    return answer === undefined ? send(res, 404, { detail: 'not found' }) : send(res, 200, answer);
  });
  await new Promise((ready) => http.listen(0, '127.0.0.1', ready));
  t.after(() => {
    http.closeAllConnections();
    http.close();
  });
  return { url: `http://127.0.0.1:${http.address().port}`, asked, submitted };
}

export function send(res, status, value) {
  res.writeHead(status, { 'content-type': 'application/json' });
  res.end(typeof value === 'string' ? value : JSON.stringify(value));
}
