// Collects the licence texts of everything built into banana-spotify.exe into THIRD-PARTY-LICENSES.txt.
//   cargo metadata --format-version 1 --locked --filter-platform x86_64-pc-windows-msvc > <json>
//   node tools/third-party-licenses.mjs <json> THIRD-PARTY-LICENSES.txt
// With --check after the output name, it fails when the file is out of date instead of writing it.
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const LICENSE_NAME = /^(licen[sc]es?|copying|notice|unlicense|copyright)([.-].*)?$/i;

/** Crates published without the text their licence asks for, by name. */
const TEXT_FOR = {
  governor: 'tools/licenses/governor.txt',
};

/** A published crate that this repository carries a changed copy of, under vendor/. */
const changed = (p) => !p.source && path.basename(path.dirname(path.dirname(p.manifest_path))) === 'vendor';

/** The crates that `start` links, following normal dependencies only. */
// By name, then by version number, so that the order doesn't depend on the order of the dependency walk.
function byNameThenVersion(a, b) {
  if (a.name !== b.name) return a.name < b.name ? -1 : 1;
  const x = a.version.split(/[.+-]/);
  const y = b.version.split(/[.+-]/);
  for (let i = 0; i < Math.max(x.length, y.length); i++) {
    const [p, q] = [x[i] ?? '', y[i] ?? ''];
    const diff = /^\d+$/.test(p) && /^\d+$/.test(q) ? Number(p) - Number(q) : p < q ? -1 : p > q ? 1 : 0;
    if (diff) return diff;
  }
  return 0;
}

export function linkedCrates(metadata, start) {
  const packages = new Map(metadata.packages.map((p) => [p.id, p]));
  const nodes = new Map(metadata.resolve.nodes.map((n) => [n.id, n]));
  const seen = new Set();
  const queue = [metadata.packages.find((p) => p.name === start && !p.source).id];
  while (queue.length) {
    const id = queue.pop();
    if (seen.has(id)) continue;
    seen.add(id);
    for (const dep of nodes.get(id).deps) if (dep.dep_kinds.some((k) => k.kind === null)) queue.push(dep.pkg);
  }
  return [...seen].map((id) => packages.get(id)).filter((p) => p.source || changed(p)).sort(byNameThenVersion);
}

function textsIn(folder) {
  const out = [];
  for (const entry of fs.readdirSync(folder, { withFileTypes: true })) {
    if (!LICENSE_NAME.test(entry.name)) continue;
    const full = path.join(folder, entry.name);
    if (entry.isFile()) out.push(full);
    else if (entry.isDirectory()) out.push(...fs.readdirSync(full).map((f) => path.join(full, f)).filter((f) => fs.statSync(f).isFile()));
  }
  return out.sort();
}

const offers = (license, id) => (license || '').replaceAll('/', ' OR ').split(/\s+OR\s+|[()]/).map((s) => s.trim()).includes(id);

export function collect(metadata) {
  const parts = [];
  for (const crate of linkedCrates(metadata, 'banana-spotify')) {
    const folder = path.dirname(crate.manifest_path);
    let files = textsIn(folder);
    // A crate from a git repository can keep its text at the top of the checkout.
    if (!files.length && crate.source?.startsWith('git+')) files = textsIn(path.dirname(folder));
    if (!files.length && TEXT_FOR[crate.name]) files = [path.join(root, TEXT_FOR[crate.name])];
    if (!files.length && offers(crate.license, 'Apache-2.0')) files = [path.join(root, 'tools/licenses/Apache-2.0.txt')];
    if (!files.length && offers(crate.license, 'MPL-2.0')) files = [path.join(root, 'tools/licenses/MPL-2.0.txt')];
    if (!files.length) throw new Error(`${crate.name} ${crate.version} (${crate.license}) ships no licence text. Add it to TEXT_FOR.`);
    const source = changed(crate)
      ? `https://github.com/banana-music/banana-spotify/tree/main/vendor/${crate.name}`
      : crate.source.startsWith('git+')
        ? crate.source.slice(4).replace(/#.*$/, '').replace(/\?rev=/, ' at ')
        : `https://crates.io/crates/${crate.name}/${crate.version}`;
    parts.push({ name: `${crate.name} ${crate.version}${changed(crate) ? ' (changed)' : ''}`, license: crate.license || 'see the text', source, files });
  }
  return parts;
}

/** One entry per part, and every distinct text once. */
export function render(parts) {
  const texts = new Map();
  const entries = parts.map((part) => {
    const numbers = part.files.map((file) => {
      const text = fs.readFileSync(file, 'utf8').replace(/\r\n?/g, '\n').trim();
      if (!texts.has(text)) texts.set(text, texts.size + 1);
      return texts.get(text);
    });
    return `${part.name}\n  Licence: ${part.license}\n  Source: ${part.source}\n  Text: ${[...new Set(numbers)].join(', ')}\n`;
  });
  return [
    'Third-party software in banana-spotify.exe\n',
    'The Spotify add-on is built from these parts, unmodified unless marked as changed. The numbers point to the texts below. The Rust standard library is included under Apache-2.0.\n',
    ...entries,
    ...[...texts].map(([text, n]) => `${'='.repeat(80)}\nText ${n}\n${'='.repeat(80)}\n\n${text}\n`),
  ].join('\n');
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const [input, output, mode] = process.argv.slice(2);
  const parts = collect(JSON.parse(fs.readFileSync(input, 'utf8').replace(/^\uFEFF/, '')));
  const text = render(parts);
  if (mode === '--check') {
    const current = fs.existsSync(output) ? fs.readFileSync(output, 'utf8').replace(/\r\n?/g, '\n') : '';
    if (current !== text) {
      console.error(`${output} does not match Cargo.lock. Run: node tools/third-party-licenses.mjs <metadata.json> ${output}`);
      process.exit(1);
    }
    console.log(`licences: ${parts.length} parts, ${output} is current`);
  } else {
    fs.writeFileSync(output, text);
    console.log(`licences: ${parts.length} parts`);
  }
}
