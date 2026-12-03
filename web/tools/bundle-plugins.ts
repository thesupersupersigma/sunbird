// Bundles plugins/*/src/index.ts into web/plugins/<name>.js (esbuild IIFE, es2023, opened by the `// @` lines
// written from plugins/<name>/manifest.ts), builds the Rust plugins into web/plugins/<name>.wasm, and lists
// both in web/plugins/index.json for the site.
// usage: node web/tools/bundle-plugins.ts   (esbuild on PATH, or ESBUILD=path/to/esbuild)
//        node web/tools/bundle-plugins.ts --out <dir> [name...]   bundles only, unlisted ones too, for dev builds
// The bundles are not committed: CI runs this for the `site` release that sunbird-tools/site deploys.
// It also writes web/version.json, what the site ships, for the runtime's update check (crates/runtime/src/update.rs):
// the loader's baked version and the CRC-32 of each loader, desktop launcher and plugin bundle.
// The native artifacts next to them come from `nu scripts/site.nu web`, which CI also runs:
//   libphoenix-{arm64,armv7}.so and libshadowhook_nothing-{arm64,armv7}.so. The site job adds
//   libphoenix-ios.dylib from the macOS ios workflow.
import { spawnSync } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from 'node:fs';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { crc32 } from 'node:zlib';

const root = fileURLToPath(new URL('../../', import.meta.url));
const esbuild = process.env.ESBUILD ?? 'esbuild';
const args = process.argv.slice(2);
const dev = args[0] === '--out';
const out = dev ? `${args[1]}/` : fileURLToPath(new URL('../plugins/', import.meta.url));
const only = dev ? args.slice(2) : [];
interface Listed {
  name: string;
  description: string;
  warning?: string;
  format?: 'wasm';
}
// One line per plugin from crates/plugin-pack.
interface Packed {
  name: string;
  manifest: { description: string; warning?: string; unlisted?: boolean };
}

// The `// @` lines crates/runtime reads in Header and permissions.rs.
const banner = (manifest: Phoenix.Manifest): string => {
  const { permissions = [] } = manifest;
  return [
    `// @description ${manifest.description}`,
    `// @version ${manifest.version}`,
    `// @author ${manifest.author}`,
    manifest.enabled === false && '// @enabled false',
    manifest.warning && `// @warning ${manifest.warning}`,
    manifest.unlisted && '// @unlisted',
    manifest.minSunbird && `// @min-sunbird ${manifest.minSunbird}`,
    permissions.length > 0 && `// @permissions ${permissions.join(' ')}`,
  ].filter((line): line is string => typeof line === 'string').join('\n');
};

const index: Listed[] = [];
for (const name of readdirSync(`${root}plugins`).sort()) {
  const entry = `${root}plugins/${name}/src/index.ts`;
  if (!existsSync(entry) || (only.length > 0 && !only.includes(name))) continue;
  const manifest: Phoenix.Manifest = (await import(pathToFileURL(`${root}plugins/${name}/manifest.ts`).href)).default;
  // Unlisted plugins, like the API demo, ship only in dev builds.
  if (manifest.unlisted && !dev) continue;
  const r = spawnSync(esbuild, [entry, '--bundle', '--format=iife', '--target=es2023', '--log-level=warning', `--banner:js=${banner(manifest)}`, `--outfile=${out}${name}.js`],
    { stdio: 'inherit' });
  if (r.status !== 0) process.exit(r.status ?? 1);
  index.push({
    name,
    description: manifest.description,
    ...(manifest.warning ? { warning: manifest.warning } : {}),
  });
}
// Rust plugins (plugins/<name>/Cargo.toml) build to web/plugins/<name>.wasm through plugin-pack.
const crates = readdirSync(`${root}plugins`)
  .filter((name) => existsSync(`${root}plugins/${name}/Cargo.toml`) && (only.length === 0 || only.includes(name)))
  .sort();
const wasm: string[] = [];
if (crates.length > 0) {
  const pack = process.env.PLUGIN_PACK
    ? [process.env.PLUGIN_PACK]
    : ['cargo', 'run', '--quiet', '--release', '--manifest-path', `${root}Cargo.toml`, '-p', 'plugin-pack', '--'];
  // Dev bundles keep panic messages and function names.
  const r = spawnSync(pack[0], [...pack.slice(1), ...(dev ? ['--dev'] : []), ...crates.map((name) => `${root}plugins/${name}`), '--out', out],
    { stdio: ['ignore', 'pipe', 'inherit'], encoding: 'utf8' });
  if (r.status !== 0) process.exit(r.status ?? 1);
  for (const line of r.stdout.split('\n').filter(Boolean)) {
    const { name, manifest }: Packed = JSON.parse(line);
    if (manifest.unlisted && !dev) continue;
    wasm.push(name);
    index.push({
      name,
      description: manifest.description,
      ...(manifest.warning ? { warning: manifest.warning } : {}),
      format: 'wasm',
    });
  }
  index.sort((a, b) => a.name.localeCompare(b.name));
}
if (dev) process.exit(0);
writeFileSync(`${out}index.json`, JSON.stringify(index, null, 2) + '\n');
// crates/runtime/src/update.rs marks the version as `phoenix-version:<version>;`. An older loader has none: `0`
// is older than every build, so nobody is told to update to it.
// Without the Android loader (a desktop-only build, `scripts/dev.ps1 -Desktop`) there is no version to ship.
const so = `${out}libphoenix-android-arm64.so`;
if (existsSync(so)) {
  const loader = readFileSync(so, 'latin1').match(/phoenix-version:([\w.-]+);/)?.[1] ?? '0';
  // Loaders up to 0.6.0 cap downloads at 8 MiB and fetch these names, so they get the 0.5.1 release's
  // stepping stone, which fetches the full loader under its new name. They also want this version's marker.
  for (const name of ['libphoenix-arm64.so', 'libphoenix-armv7.so']) {
    const path = `${out}${name}`;
    if (!existsSync(path)) continue;
    const bytes = readFileSync(path);
    const slot = bytes.indexOf(`phoenix-version:${'#'.repeat(47)};`);
    if (slot < 0) throw new Error(`${name} has no marker slot`);
    bytes.fill(0, slot, slot + 64);
    bytes.write(`phoenix-version:${loader};`, slot, 'latin1');
    writeFileSync(path, bytes);
  }
  // Installed loaders refuse a download over `fetch::LIMIT`, so a larger loader never reaches them.
  const limit = Number(
    readFileSync(fileURLToPath(new URL('../../crates/runtime/src/fetch.rs', import.meta.url)), 'utf8').match(
      /pub const LIMIT: usize = (\d+) << 20;/,
    )?.[1] ?? NaN,
  ) * 2 ** 20;
  if (!(limit > 0)) throw new Error('no LIMIT in crates/runtime/src/fetch.rs');
  const loaders = readdirSync(out)
    .filter((name) => /^(libphoenix-.*\.(so|dylib)|phoenix-.*\.dll)$/.test(name))
    .sort();
  for (const name of loaders) {
    const size = statSync(`${out}${name}`).size;
    if (size > limit) throw new Error(`${name} is ${size} bytes, over the ${limit} byte download limit`);
  }
  const loader_crcs = Object.fromEntries(loaders.map((name) => [name, crc32(readFileSync(`${out}${name}`))]));
  // The desktop launchers compare these with their own copy and replace themselves before starting Discord.
  const launcher_crcs = Object.fromEntries(
    ['sunbird-linux.sh', 'sunbird-macos.sh', 'sunbird-windows-x86_64.exe', 'sunbird-windows-aarch64.exe']
      .filter((name) => existsSync(`${out}${name}`))
      .map((name) => [name, crc32(readFileSync(`${out}${name}`))]),
  );
  const plugins = Object.fromEntries(
    index.filter(({ format }) => format !== 'wasm').map(({ name }) => [name, crc32(readFileSync(`${out}${name}.js`))]),
  );
  // Older runtimes read only `plugins`, so they never ask for a .wasm.
  const wasm_plugins = Object.fromEntries(wasm.map((name) => [name, crc32(readFileSync(`${out}${name}.wasm`))]));
  writeFileSync(
    fileURLToPath(new URL('../version.json', import.meta.url)),
    JSON.stringify({ loader, loader_crcs, launcher_crcs, plugins, wasm_plugins }, null, 2) + '\n',
  );
} else {
  console.log('no libphoenix-android-arm64.so, leaving web/version.json as it is');
}
console.log(`bundled ${index.map((p) => p.name).join(', ')}`);
