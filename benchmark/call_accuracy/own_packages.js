// own_packages.js — what a project's own package names stand for in its source.
//
// Tests, examples and sibling packages import a project by its name
// (`import { z } from 'zod/v4'`). Nothing is installed or built here, so the
// compiler has to be told where that leads, or it drops those calls from the
// truth without a word. Each mapping is the one the project itself builds or
// tests with — never ragpilot's own guess.
const fs = require('fs'), path = require('path');
const json = f => JSON.parse(fs.readFileSync(f, 'utf8'));

const SOURCES = {
  // Path mappings the project type-checks with.
  zustand: root => tsconfig(root, 'tsconfig.json'),
  slidev: root => tsconfig(root, 'tsconfig.json'),
  // The same names published from source to JSR.
  hono: root => exported(root, 'hono', json(path.join(root, 'jsr.json')).exports, v => v),
  // build.config.mjs bundles src/<entry>.ts into dist/<entry>.mjs.
  h3: root => exported(root, 'h3', json(path.join(root, 'package.json')).exports,
    v => (v.default || v).replace('./dist/', './src/').replace(/\.mjs$/, '.ts')),
  // The condition its own tests and type checks run under.
  zod: root => Object.assign({}, ...['zod', 'mini'].map(dir => {
    const base = path.join(root, 'packages', dir), own = json(path.join(base, 'package.json'));
    return exported(base, own.name, own.exports, v => v['@zod/source']);
  })),
  // types/index.d.ts: the package is its client and its node side together.
  vitepress: root => ({
    vitepress: [both(root, ['src/client/index.ts', 'src/node/index.ts'])],
    'vitepress/client': [path.join(root, 'src/client/index.ts')],
    'vitepress/theme': [path.join(root, 'src/client/theme-default/index.ts')],
    'vitepress/theme-without-fonts': [path.join(root, 'src/client/theme-default/without-fonts.ts')],
    'vitepress/dist/*': [path.join(root, 'src/*')],
  }),
};

function tsconfig(root, file) {
  const {config, error} = require('typescript').readConfigFile(path.join(root, file), f => fs.readFileSync(f, 'utf8'));
  if (error) throw new Error(`${file}: ${error.messageText}`);
  return Object.fromEntries(Object.entries(config.compilerOptions.paths).map(([k, v]) => [k, v.map(p => path.join(root, p))]));
}
function exported(base, name, entries, source) {
  const found = Object.entries(entries).filter(([k, v]) => k !== './package.json' && source(v));
  return Object.fromEntries(found.map(([k, v]) => [name + k.slice(1), [path.join(base, source(v))]]));
}
function both(root, files) {
  const entry = path.join(__dirname, path.basename(root) + '-entry.ts');
  fs.writeFileSync(entry, files.map(f => `export * from ${JSON.stringify(path.join(root, f))}\n`).join(''));
  return entry;
}

module.exports = root => {
  const source = SOURCES[path.basename(root)];
  if (!source) return {};
  const paths = source(root);
  for (const [name, files] of Object.entries(paths))
    if (!name.includes('*') && !files.some(f => fs.existsSync(f))) console.error(`${name}: ${files} does not exist`);
  return paths;
};
