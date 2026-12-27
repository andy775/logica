#!/usr/bin/env node
// Says whether a release may carry an approved DLA package on without a new approval: only when
// nothing that goes into it changed (RELEASING.md, "Carrying an approved package").
//
//   node scripts/dla-package.mjs record --design <design.json> --candidate <tag>
//        --bitstream <file> --firmware <file> --package <file>
//     prints the record of a tested package, for the maintainer to approve in a pull request.
//
//   node scripts/dla-package.mjs unchanged --approved <record> --commit <40 hex digits>
//        --bitstream <file> --firmware <file> --package <file> --repacked <file>
//     exits with 0 only when all of it is as approved. --firmware is the MCU image built from the
//     commit, --package the approved package, and --repacked a package made now, with the commit's
//     own tool, from that firmware, the approved bitstream and the record's commit.
import { readFileSync, realpathSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { Failure, ROOT, designAt, isCommit, isObject, isSha256, sha256, stop } from './gateware-build.mjs';

const IMAGES = ['bitstream', 'firmware', 'package'];
/** What gateware/release.json says of the design beside its files. */
const SETTINGS = ['top', 'interface', 'suite', 'seeds'];
const COMMANDS = {
  record: ['design', 'candidate', ...IMAGES],
  unchanged: ['approved', 'commit', ...IMAGES, 'repacked'],
};
const USAGE = `usage: ${Object.entries(COMMANDS).map(([name, options]) => `dla-package.mjs ${name} ${options.map((o) => `--${o} <...>`).join(' ')}`).join('\n       ')}`;
const NEW_APPROVAL = 'The release needs a release candidate with a new package, and its approval.';

function read(path) {
  let bytes;
  try {
    bytes = readFileSync(path);
  } catch (error) {
    stop(`${path} cannot be read (${error.code}). Name the right file.`);
  }
  return bytes.length > 0 ? bytes : stop(`${path} is empty. Make or download it again.`);
}

function readJson(path) {
  let value;
  try {
    value = JSON.parse(read(path));
  } catch (error) {
    if (error instanceof Failure) throw error;
  }
  return isObject(value) ? value : stop(`${path} is not a JSON object. Take the file as the script wrote it.`);
}

const areFiles = (files) => isObject(files) && Object.keys(files).length > 0 && Object.values(files).every(isSha256);

/** The package holds both images as they are, so a file from another build shows at once. */
function checkPair(images) {
  for (const name of ['bitstream', 'firmware']) {
    if (!images.package.includes(images[name])) stop(`The package does not hold the ${name} that was given. Take all three files from the same release candidate.`);
  }
}

function record({ design: path, candidate }, images) {
  const design = readJson(path);
  if (!isCommit(design.commit) || !areFiles(design.files) || !SETTINGS.every((name) => design[name])) stop(`${path} is not a complete design.json of gateware-build.mjs.`);
  if (design.bitstream?.sha256 !== sha256(images.bitstream)) stop(`The bitstream is not the one ${path} describes. Take both from the same build.`);
  if (!/^v\d+\.\d+\.\d+-rc\.[1-9]\d*$/.test(candidate)) stop('--candidate is the tag of the release candidate that was tested, such as v0.3.0-rc.1.');
  checkPair(images);
  const settings = Object.fromEntries(SETTINGS.map((name) => [name, design[name]]));
  return { state: 'approved', candidate, commit: design.commit, ...settings, ...Object.fromEntries(IMAGES.map((name) => [name, sha256(images[name])])), files: design.files };
}

/** Every difference between the approved record and what the release would carry. */
export function differences(approved, now) {
  const found = [];
  for (const name of new Set([...Object.keys(approved.files), ...Object.keys(now.files)])) {
    if (!(name in now.files)) found.push(`${name} no longer goes into the design`);
    else if (!(name in approved.files)) found.push(`${name} is new in the design`);
    else if (approved.files[name] !== now.files[name]) found.push(`${name} changed`);
  }
  for (const name of SETTINGS) if (approved[name] !== now[name]) found.push(`"${name}" of the design is ${now[name]}, and of the approved one ${approved[name]}`);
  for (const name of IMAGES) if (approved[name] !== now[name]) found.push(`the ${name} is another file than the approved one`);
  if (approved.package !== now.repacked) found.push('packing the same images today gives another package, so its format, version or fields changed');
  return found;
}

function unchanged({ approved: path, commit, repacked }, images, root) {
  const approved = readJson(path);
  if (approved.state === 'candidate') stop(`${path} asks for a new candidate, so there is no approved package to carry. ${NEW_APPROVAL}`);
  const whole = approved.state === 'approved' && isCommit(approved.commit) && areFiles(approved.files) && SETTINGS.every((name) => approved[name]) && IMAGES.every((name) => isSha256(approved[name]));
  if (!whole) stop(`${path} is not a complete record of an approved package. Make it with the command record.`);
  if (!isCommit(commit)) stop('--commit is the full commit of the release, 40 hexadecimal digits.');
  const { pins, files } = designAt(root, commit);
  const hashes = Object.fromEntries(IMAGES.map((name) => [name, sha256(images[name])]));
  const found = differences(approved, { ...pins, files, ...hashes, repacked: sha256(read(repacked)) });
  if (found.length > 0) stop(`The approved package of ${approved.candidate} cannot be carried on:\n${found.map((f) => `  - ${f}`).join('\n')}\n${NEW_APPROVAL}`);
  checkPair(images);
  return `The package of ${approved.candidate} is unchanged, SHA-256 ${approved.package}. The release may carry it.`;
}

export function main(args, { root = ROOT, out = console.log, err = console.error } = {}) {
  try {
    const [command, ...rest] = args;
    const names = Object.hasOwn(COMMANDS, command ?? '') ? COMMANDS[command] : stop(USAGE);
    let options;
    try {
      options = parseArgs({ args: rest, options: Object.fromEntries(names.map((name) => [name, { type: 'string' }])) }).values;
    } catch {
      stop(USAGE);
    }
    if (names.some((name) => !options[name])) stop(`An option is missing, and nothing is taken as unchanged without all of them.\n${USAGE}`);
    const images = Object.fromEntries(IMAGES.map((name) => [name, read(options[name])]));
    out(command === 'record' ? JSON.stringify(record(options, images), null, 2) : unchanged(options, images, root));
    return 0;
  } catch (error) {
    if (!(error instanceof Failure)) throw error;
    err(`error: ${error.message}`);
    return 1;
  }
}

if (process.argv[1] && fileURLToPath(import.meta.url) === realpathSync(process.argv[1])) process.exitCode = main(process.argv.slice(2));
