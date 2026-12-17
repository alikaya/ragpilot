// truth_ts.js <project> <out.json> — every definition and the calls that reach it,
// according to the TypeScript compiler.
const ts = require('typescript'), fs = require('fs'), path = require('path'), cp = require('child_process');
const root = path.resolve(process.argv[2]), paths = require('./own_packages')(root);
const files = cp.execSync("git ls-files '*.ts' '*.tsx'", {cwd: root}).toString().trim().split('\n')
  .filter(f => !f.endsWith('.d.ts')).map(f => path.join(root, f));
const opts = {target: ts.ScriptTarget.ESNext, module: ts.ModuleKind.ESNext, moduleResolution: ts.ModuleResolutionKind.Bundler,
  allowImportingTsExtensions: true, noEmit: true, paths, jsx: ts.JsxEmit.ReactJSX, strict: true, skipLibCheck: true, lib: ['lib.esnext.d.ts','lib.dom.d.ts','lib.dom.iterable.d.ts'], types: []};
const prog = ts.createProgram(files, opts), ck = prog.getTypeChecker();
const rel = f => path.relative(root, f);
const inProj = new Set(files);
const key = d => { const sf = d.getSourceFile(); const n = d.name || d; const q = sf.getLineAndCharacterOfPosition(n.getStart()); return rel(sf.fileName) + ':' + q.character + ':' + (q.line + 1); };
// Definitions are the kinds ragpilot records as symbols.
const defs = {}; const calls = {};
const cont = n => { for (let p = n.parent; p; p = p.parent) { if (ts.isClassLike(p) || ts.isInterfaceDeclaration(p)) return p.name ? p.name.text : ''; if (ts.isFunctionLike(p)) return ''; } return ''; };
function addDef(n) { defs[key(n)] = {name: n.name.text, container: cont(n), path: rel(n.getSourceFile().fileName), line: +key(n).split(':').pop()}; }
function visitD(n) {
  if ((ts.isFunctionDeclaration(n) || ts.isClassDeclaration(n) || (ts.isMethodDeclaration(n) && n.name && ts.isIdentifier(n.name))) && n.name) addDef(n);
  else if (ts.isVariableDeclaration(n) && ts.isIdentifier(n.name) && n.initializer && ts.isArrowFunction(n.initializer)) addDef(n);
  ts.forEachChild(n, visitD);
}
function declsOf(id) {
  let s = ck.getSymbolAtLocation(id); if (!s) return [];
  if (s.flags & ts.SymbolFlags.Alias) s = ck.getAliasedSymbol(s);
  return s.declarations || [];
}
function visitC(n) {
  if (ts.isCallExpression(n) || ts.isNewExpression(n) || ts.isTaggedTemplateExpression(n)) {
    let e = n.expression || n.tag; while (ts.isParenthesizedExpression(e) || ts.isNonNullExpression(e)) e = e.expression;
    const id = ts.isIdentifier(e) ? e : ts.isPropertyAccessExpression(e) ? e.name : null;
    if (id) {
      let ds = declsOf(id).filter(d => inProj.has(d.getSourceFile().fileName));
      if (!ds.some(d => d.name && defs[key(d)])) {
        // `const { save } = useForm()`: the name is declared here, the function
        // it stands for is the one the compiler takes the signature from.
        let d = (ck.getResolvedSignature(n) || {}).declaration;
        if (d && (ts.isArrowFunction(d) || ts.isFunctionExpression(d)) && ts.isVariableDeclaration(d.parent)) d = d.parent;
        if (d && d.name && inProj.has(d.getSourceFile().fileName)) ds = [d];
      }
      const sf = n.getSourceFile(), line = sf.getLineAndCharacterOfPosition(id.getStart()).line + 1;
      const seen = new Set();
      for (const d of ds) { if (!d.name) continue; const k = key(d); if (seen.has(k)) continue; seen.add(k);
        (calls[k] = calls[k] || []).push({path: rel(sf.fileName), line, name: id.text}); }
    }
  }
  ts.forEachChild(n, visitC);
}
for (const f of files) visitD(prog.getSourceFile(f));
for (const f of files) visitC(prog.getSourceFile(f));
const out = Object.entries(defs).map(([k, d]) => ({...d, calls: calls[k] || []}));
fs.writeFileSync(process.argv[3], JSON.stringify(out));
fs.writeFileSync(process.argv[3] + '.files', JSON.stringify(files.map(rel)));
console.log(rel(root) || root, 'definitions', out.length, 'called', out.filter(d => d.calls.length).length, 'calls', out.reduce((a, d) => a + d.calls.length, 0));
