// truth_vue.js <project> <out.json> — like truth_ts.js, for projects with Vue
// components: Vue's own language tools turn each component into TypeScript,
// the TypeScript compiler resolves it, and positions are mapped back.
//
// In a template, `@click="save"` is a call of `save`, and a tag is a call of
// the component it names (the definition is the file, under its name).
const ts = require('typescript'), fs = require('fs'), path = require('path'), cp = require('child_process');
const vue = require('@vue/language-core'), {proxyCreateProgram} = require('@volar/typescript');
const root = path.resolve(process.argv[2]), paths = require('./own_packages')(root);
const files = cp.execSync("git ls-files '*.ts' '*.tsx' '*.js' '*.vue'", {cwd: root, maxBuffer: 1 << 28}).toString().trim().split('\n')
  .filter(f => !f.endsWith('.d.ts') && !/\.min\.js$/.test(f)).map(f => path.join(root, f)).filter(f => fs.existsSync(f));
const opts = {target: ts.ScriptTarget.ESNext, module: ts.ModuleKind.ESNext, moduleResolution: ts.ModuleResolutionKind.Bundler, allowJs: true, checkJs: true,
  allowImportingTsExtensions: true, noEmit: true, paths, jsx: ts.JsxEmit.Preserve, strict: true, skipLibCheck: true, types: [], allowNonTsExtensions: true,
  lib: ['lib.esnext.d.ts','lib.dom.d.ts','lib.dom.iterable.d.ts']};
let language;
const createProgram = proxyCreateProgram(ts, ts.createProgram, (ts, o) => ({
  languagePlugins: [vue.createVueLanguagePlugin(ts, o.options, vue.getDefaultCompilerOptions(), id => id)],
  setup: l => { language = l; },
}));
const host = ts.createCompilerHost(opts);
const prog = createProgram({rootNames: files, options: opts, host}), ck = prog.getTypeChecker();
const rel = f => path.relative(root, f), text = new Map();
const source = f => { if (!text.has(f)) text.set(f, fs.readFileSync(f, 'utf8')); return text.get(f); };
const lineAt = (s, at) => s.slice(0, at).split('\n').length;

// Offset in the file on disk, or undefined for code Vue's tools made up.
function original(sf, at) {
  if (!sf.fileName.endsWith('.vue')) return at;
  const script = language.scripts.get(sf.fileName), service = script.generated.languagePlugin.typescript.getServiceScript(script.generated.root);
  const map = language.maps.get(service.code, script);
  for (const [o] of map.toSourceLocation(at - source(sf.fileName).length)) return o;
}
const place = n => { const sf = n.getSourceFile(); const at = original(sf, n.getStart(sf)); return at === undefined ? null : {file: sf.fileName, at, id: sf.fileName + ':' + at}; };

const defs = {}, calls = {}, seen = new Set();
const cont = n => { for (let p = n.parent; p; p = p.parent) { if (ts.isClassLike(p) || ts.isInterfaceDeclaration(p)) return p.name ? p.name.text : ''; if (ts.isFunctionLike(p)) return ''; } return ''; };
function addDef(n) {
  const p = place(n.name); if (!p || n.name.text.startsWith('__VLS')) return;
  defs[p.id] = {name: n.name.text, container: cont(n), path: rel(p.file), line: lineAt(source(p.file), p.at)};
}
function visitD(n) {
  if ((ts.isFunctionDeclaration(n) || ts.isClassDeclaration(n) || (ts.isMethodDeclaration(n) && n.name && ts.isIdentifier(n.name))) && n.name) addDef(n);
  else if (ts.isVariableDeclaration(n) && ts.isIdentifier(n.name) && n.initializer && ts.isArrowFunction(n.initializer)) addDef(n);
  ts.forEachChild(n, visitD);
}
for (const f of files) {
  visitD(prog.getSourceFile(f));
  if (f.endsWith('.vue')) defs[f] = {name: path.basename(f, '.vue'), container: '', path: rel(f), line: 1, component: true};
}

const real = s => s && s.flags & ts.SymbolFlags.Alias ? ck.getAliasedSymbol(s) : s;
// The definition a declaration belongs to.
function defOf(d) {
  if (!d) return;
  if ((ts.isArrowFunction(d) || ts.isFunctionExpression(d)) && d.parent && ts.isVariableDeclaration(d.parent)) d = d.parent;
  const p = d.name && place(d.name);
  return p && defs[p.id] ? p.id : undefined;
}
function add(ids, file, at, name) {
  for (const id of new Set(ids)) {
    if (!id || seen.has(id + '<' + file + ':' + at)) continue;
    seen.add(id + '<' + file + ':' + at);
    (calls[id] = calls[id] || []).push({path: rel(file), line: lineAt(source(file), at), name});
  }
}
const callees = (id, signature) => {
  const found = ((real(ck.getSymbolAtLocation(id)) || {}).declarations || []).map(defOf).filter(Boolean);
  return found.length ? found : [defOf(signature && signature.declaration)];
};
const nameOf = e => {
  while (ts.isParenthesizedExpression(e) || ts.isNonNullExpression(e)) e = e.expression;
  // An imported name in a template: `__VLS_unwrap(name, …)[0](…)`.
  if (ts.isElementAccessExpression(e) && ts.isCallExpression(e.expression) && e.expression.expression.getText() === '__VLS_unwrap') e = e.expression.arguments[0];
  return ts.isIdentifier(e) ? e : ts.isPropertyAccessExpression(e) ? e.name : null;
};
function visitC(n) {
  if (ts.isCallExpression(n) || ts.isNewExpression(n)) {
    const id = nameOf(n.expression), p = id && place(id);
    if (p && source(p.file).startsWith(id.text, p.at)) add(callees(id, ck.getResolvedSignature(n)), p.file, p.at, id.text);
  } else if (ts.isIdentifier(n) && n.getSourceFile().fileName.endsWith('.vue')) {
    const p = place(n), src = p && source(p.file);
    if (p && src.startsWith(n.text, p.at) && /(@|v-on:)[\w:.-]+=["']\s*([\w$]+\.)*$/.test(src.slice(Math.max(0, p.at - 200), p.at)) && /^\s*["']/.test(src.slice(p.at + n.text.length)))
      add(callees(n, ck.getTypeAtLocation(n).getCallSignatures()[0]), p.file, p.at, n.text);
  }
  ts.forEachChild(n, visitC);
}
// Tags come from the template itself; what their names mean, from the script.
function tags(f) {
  const template = language.scripts.get(f).generated.root.ir.template;
  if (!template || !template.ast) return;
  const sf = prog.getSourceFile(f);
  const scope = new Map();
  (function names(n) {
    if ((ts.isImportClause(n) || ts.isImportSpecifier(n)) && n.name && !scope.has(n.name.text)) scope.set(n.name.text, n.name);
    // `const Chart = defineAsyncComponent(() => import('./Chart.vue'))`
    if (ts.isVariableDeclaration(n) && ts.isIdentifier(n.name) && n.initializer && /^defineAsyncComponent\(/.test(n.initializer.getText(sf)))
      (function source(i) {
        if (ts.isCallExpression(i) && i.expression.kind === ts.SyntaxKind.ImportKeyword) scope.set(n.name.text, i.arguments[0]);
        else ts.forEachChild(i, source);
      })(n.initializer);
    ts.forEachChild(n, names);
  })(sf);
  (function walk(n) {
    if (n.type === 1) {
      const pascal = n.tag.replace(/(^|-)(\w)/g, (_, __, c) => c.toUpperCase());
      const id = scope.get(n.tag) || scope.get(pascal) || scope.get(pascal[0].toLowerCase() + pascal.slice(1));
      const s = n.tag && /[A-Z-]/.test(n.tag) && id && real(ck.getSymbolAtLocation(id));
      const file = s && s.declarations && s.declarations[0].getSourceFile().fileName;
      if (file && file.endsWith('.vue') && defs[file]) add([file], f, template.startTagEnd + n.loc.start.offset, n.tag);
    }
    for (const c of n.children || n.branches || []) walk(c);
  })(template.ast);
}
for (const f of files) { visitC(prog.getSourceFile(f)); if (f.endsWith('.vue')) tags(f); }
const out = Object.entries(defs).map(([k, d]) => ({...d, calls: calls[k] || []}));
fs.writeFileSync(process.argv[3], JSON.stringify(out));
fs.writeFileSync(process.argv[3] + '.files', JSON.stringify(files.map(rel)));
const inVue = out.reduce((a, d) => a + d.calls.filter(c => c.path.endsWith('.vue')).length, 0);
console.log(rel(root) || root, 'definitions', out.length, 'called', out.filter(d => d.calls.length).length, 'calls', out.reduce((a, d) => a + d.calls.length, 0), 'from components', inVue);
