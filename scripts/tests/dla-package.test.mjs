// dla-package.mjs: a package is carried on only when nothing that goes into it changed.
import assert from 'node:assert/strict';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { differences, main } from '../dla-package.mjs';
import { designAt, sha256 } from '../gateware-build.mjs';
import { BITSTREAM, PINS, repository } from './made-up-server.mjs';

const FIRMWARE = Buffer.from('a made-up firmware image');
const PACKAGE = Buffer.concat([Buffer.from('head'), FIRMWARE, Buffer.from('middle'), BITSTREAM]);
const SCRIPT = PINS.script;

/** An approved package in a folder of its own, and the commands on it. */
function approved(t) {
  const repo = repository(t);
  const at = (name) => join(repo.root, name);
  const put = (name, content) => (writeFileSync(at(name), content), at(name));
  const files = { bitstream: put('b.bin', BITSTREAM), firmware: put('f.bin', FIRMWARE), package: put('p.fw', PACKAGE) };
  const { top, interface: number, suite, seeds } = PINS;
  const design = { commit: repo.first, top, interface: number, suite, seeds, bitstream: { sha256: sha256(BITSTREAM) }, files: designAt(repo.root, repo.first).files };
  const run = (command, options) => {
    const said = [];
    const args = Object.entries({ ...files, ...options }).flatMap(([name, value]) => (value === undefined ? [] : [`--${name}`, value]));
    const code = main([command, ...args], { root: repo.root, out: (text) => said.push(text), err: (text) => said.push(text) });
    return { code, text: said.join('\n') };
  };
  const record = (options) => run('record', { design: put('design.json', JSON.stringify(design)), candidate: 'v0.3.0-rc.1', ...options });
  const made = record();
  assert.equal(made.code, 0, made.text);
  const unchanged = (options) => run('unchanged', { approved: put('dla32.json', made.text), commit: repo.first, repacked: files.package, ...options });
  return { ...repo, put, design, record, made: JSON.parse(made.text), unchanged };
}

test('an unchanged package may be carried by a later commit', (t) => {
  const { commit, unchanged, made } = approved(t);
  assert.equal(made.state, 'approved');
  assert.equal(made.package, sha256(PACKAGE));
  const later = commit({ 'README.md': 'something else', 'gateware/made/README.md': 'not a source' });
  const { code, text } = unchanged({ commit: later });
  assert.equal(code, 0, text);
  assert.match(text, /package of v0\.3\.0-rc\.1 is unchanged/);
});

test('any change to what goes into the design needs a new approval', (t) => {
  const { commit, unchanged, script } = approved(t);
  const pins = (change) => ({ 'gateware/release.json': JSON.stringify({ ...PINS, ...change }) });
  const whole = pins({});
  for (const [files, message] of [
    [{ 'gateware/made/rtl/top.v': 'module made_top; wire x; endmodule\n' }, /top\.v changed/],
    [{ 'gateware/made/rtl/top.v': 'module made_top; endmodule\n', 'gateware/part/rtl/part.v': '// a comment\nmodule part; endmodule\n' }, /part\.v changed/],
    [{ 'gateware/part/rtl/part.v': 'module part; endmodule\n', 'gateware/made/constraints/top.fdc': 'create_clock slower\n' }, /top\.fdc changed/],
    [{ 'gateware/made/constraints/top.fdc': 'create_clock\n', [SCRIPT]: script.replace('gen_bit', 'pnr -fast\ngen_bit') }, /build_made\.tcl changed/],
    [{ [SCRIPT]: `${script}add_design "$here/rtl/more.v"\n`, 'gateware/made/rtl/more.v': 'x' }, /more\.v is new in the design/],
    [{ [SCRIPT]: script.replace('add_design "$here/../part/rtl/part.v"\n', '') }, /part\.v no longer goes into the design/],
    [{ [SCRIPT]: script, ...pins({ suite: 'PDS_2025.1' }) }, /"suite" of the design is PDS_2025\.1/],
    [pins({ seeds: 4 }), /"seeds" of the design is 4, and of the approved one 1/],
    [pins({ interface: 4 }), /"interface" of the design is 4, and of the approved one 3/],
    [pins({ usage_percent: { LUT: 90 } }), /release\.json changed/],
    [{ ...whole, 'gateware/part/rtl/part.v': null }, /has no gateware\/part\/rtl\/part\.v/],
  ]) {
    const { code, text } = unchanged({ commit: commit(files) });
    assert.equal(code, 1, text);
    assert.match(text, message);
  }
});

test('another design in the pins is a change, with its script and name', (t) => {
  const { commit, unchanged, script } = approved(t);
  const next = { ...PINS, script: 'gateware/made/build_next.tcl', top: 'next_top', interface: 4 };
  const { code, text } = unchanged({ commit: commit({ 'gateware/release.json': JSON.stringify(next), [next.script]: script.replace(PINS.top, next.top) }) });
  assert.equal(code, 1);
  for (const message of [/build_next\.tcl is new/, /build_made\.tcl no longer/, /"top" of the design is next_top/, /"interface" of the design is 4/, /needs a release candidate/]) assert.match(text, message);
});

test('any other image, package or way of packing needs a new approval', (t) => {
  const { put, unchanged } = approved(t);
  const other = put('other', Buffer.concat([PACKAGE, Buffer.from('.')]));
  for (const [option, message] of [
    ['firmware', /the firmware is another file/], ['bitstream', /the bitstream is another file/],
    ['package', /the package is another file/], ['repacked', /its format, version or fields changed/],
  ]) {
    const { code, text } = unchanged({ [option]: other });
    assert.equal(code, 1);
    assert.match(text, message);
  }
});

test('nothing passes when something is missing', (t) => {
  const { put, made, unchanged, record, design } = approved(t);
  for (const option of ['approved', 'commit', 'bitstream', 'firmware', 'package', 'repacked']) {
    const { code, text } = unchanged({ [option]: undefined });
    assert.equal(code, 1, option);
    assert.match(text, /An option is missing/);
  }
  for (const name of Object.keys(made).filter((key) => key !== 'candidate')) {
    const { code, text } = unchanged({ approved: put('less.json', JSON.stringify({ ...made, [name]: undefined })) });
    assert.equal(code, 1, name);
    assert.match(text, /not a complete record/);
  }
  assert.match(unchanged({ approved: put('c.json', '{"state":"candidate"}') }).text, /asks for a new candidate/);
  assert.match(unchanged({ approved: put('c.json', '[]') }).text, /not a JSON object/);
  assert.match(unchanged({ package: put('empty', '') }).text, /is empty/);
  assert.match(unchanged({ package: 'nowhere.fw' }).text, /cannot be read \(ENOENT\)/);
  assert.match(unchanged({ commit: 'main' }).text, /full commit/);
  assert.match(record({ candidate: 'v0.3.0' }).text, /tag of the release candidate/);
  assert.match(record({ design: put('d.json', JSON.stringify({ ...design, files: {} })) }).text, /not a complete design\.json/);
  assert.match(record({ bitstream: put('x', 'other') }).text, /not the one .* describes/);
  assert.match(record({ firmware: put('x', 'other') }).text, /does not hold the firmware/);
  assert.equal(main(['approve'], { err: () => {} }), 1);
});

test('the comparison finds nothing only when all is equal', (t) => {
  const { made } = approved(t);
  const now = { ...made, repacked: made.package };
  assert.deepEqual(differences(made, now), []);
  for (const name of Object.keys(now).filter((key) => !['state', 'candidate', 'commit', 'files'].includes(key))) {
    assert.ok(differences(made, { ...now, [name]: undefined }).length > 0, name);
  }
});
